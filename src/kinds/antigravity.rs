//! Antigravity CLI agents (`agy`), one tmux session each.
//!
//! The state and the model are read from the screen: agy keeps no file that says a turn runs or
//! waits, and its conversations name the model by an internal number. The footer, the last line,
//! says `esc to cancel` at its left while busy, also under a dialog, and `? for shortcuts` at its
//! prompt, whose input box ends in a rule right above it. Its right holds
//! `[<mode> · ]<model> · <effort>`, then items such as `⚑ 1 needs you`. A dialog takes the input
//! box's place, so it is known by its shape: numbered options with a cursor, and no rule above the
//! footer.
//!
//! The last message comes from agy's SQLite files, through the `sqlite3` CLI, read only:
//! `conversation_summaries.db` maps a folder to its conversations (`workspace_uris`), and
//! `conversations/<id>.db` holds the steps, whose payloads are protobuf. These are agy internals
//! (1.5.25 wrote the fixtures' tables; 1.6.1 still reads the same), so every column and field read
//! here is pinned by a fixture test.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use super::look::{Front, Look};
use super::sqlite::{query, sql_text, uri_path};
use super::transcript::cut;
use super::{Clear, Ctx, Kind, StartArgs, Table};
use crate::app::{self, APP};
use crate::config::{AntigravityConfig, Config};
use crate::state::{AgentState, Source, State};
use crate::tmux::Pane;

pub const KIND: Kind = Kind {
    name: "antigravity",
    tables,
    envs: |c| c.kind.antigravity.iter_mut().map(|k| &mut k.env).collect(),
    secret_envs: |c| {
        c.kind
            .antigravity
            .iter_mut()
            .map(|k| &mut k.secret_env)
            .collect()
    },
    folders: |c| match &mut c.kind.antigravity {
        Some(k) => vec![&mut k.dir, &mut k.data_dir],
        None => Vec::new(),
    },
    folder_keys: &["dir", "data_dir"],
    validate,
    template: TEMPLATE,
    model_help: Some("an `agy models` id for antigravity"),
    effort_help: None,
    prompt_marks: |c| c.kind.antigravity.iter().flat_map(prompt_marks).collect(),
    // agy asks one too (`TRUST_MARK`), but a start does not stop on it yet.
    trust_question: None,
    read,
    start,
    clear: Some(clear),
    restart: Some(restart),
    screen_idle_is_proof: true,
    front: |c, look| match &c.kind.antigravity {
        Some(config) => front(look, config),
        None => Front::NoInputBox,
    },
};

/// Kept on the tmux session, so a restart finds them.
const DIR_OPTION: &str = app::option!("dir");
const MODEL_OPTION: &str = app::option!("model");
/// The repository settings file agy was started with, when `repo_settings` passed one.
const SETTINGS_OPTION: &str = app::option!("settings");
/// What `repo_settings` passes, relative to the folder agy starts in.
const REPO_SETTINGS: &str = ".agents/settings.json";
/// Asked once per folder, on the first start there.
const TRUST_MARK: &str = "Do you trust the contents of this project?";
/// What agy shows at the bottom left while it waits at its prompt for the next turn.
const IDLE_MARK: &str = "? for shortcuts";
/// The bottom lines, where the busy mark and the status line are. Text above them is the
/// conversation, which may quote either.
const STATUS_LINES: usize = 3;
/// The step type of a model's answer.
const RESPONSE_STEP: u32 = 15;
/// The answers looked through for one with text; the newest may hold only tool calls.
const RESPONSES_LOOKED_AT: u32 = 50;
/// The longest last message kept, for the detail pane.
const LAST_MAX_CHARS: usize = 4000;

/// The antigravity kind is opt-in, so the template only shows it, commented out.
const TEMPLATE: &str = "
# Antigravity CLI agents (`agy`): uncomment to offer them.
# [kind.antigravity]
# prefix = \"G\"
# dir = \"/path/to/project\"
# Pass the start folder's .agents/settings.json to agy. The file comes with the repository,
# so turn this on only for repositories you trust.
# repo_settings = false
";

fn tables(config: &Config) -> Vec<Table<'_>> {
    let table = config.kind.antigravity.iter().map(|c| Table {
        name: KIND.name.into(),
        prefix: &c.prefix,
        clear: Some(Clear::Types(CLEAR.into())),
        model_in_form: true,
    });
    table.collect()
}

fn validate(config: &Config) -> Result<()> {
    // Without it the model shown and kept for a restart would not be the one running.
    if let Some(g) = &config.kind.antigravity
        && !g.command.contains("{model}")
    {
        bail!(
            "kind.antigravity.command must contain {{model}}, got {:?}",
            g.command
        );
    }
    Ok(())
}

fn kind_config(ctx: &Ctx) -> Result<&AntigravityConfig> {
    ctx.config
        .kind
        .antigravity
        .as_ref()
        .context("kind.antigravity is not in the config")
}

fn bottom(screen: &str) -> Vec<&str> {
    super::bottom(screen, STATUS_LINES)
}

/// What agy's questions show: the configured approval mark, a file creation and the folder trust.
pub fn prompt_marks(config: &AntigravityConfig) -> [&str; 3] {
    [&config.approval_mark, "Allow creation", TRUST_MARK]
}

/// A question at the bottom comes first: the busy mark stays there while agy waits on one. A
/// question further up is the conversation quoting it. Idle needs the idle mark in the footer
/// with the input box right above it, the evidence that no dialog took the box's place: a screen
/// without both may be a dialog or not agy at all, so it is `Unknown`, never idle.
pub fn state_of(screen: &str, config: &AntigravityConfig) -> State {
    let shows = |mark: &str| bottom(screen).iter().any(|l| l.contains(mark));
    if question(screen, config).is_some() {
        State::Waiting
    } else if shows(&config.busy_mark) {
        State::Working
    } else if footer(screen).is_some_and(|(f, above)| f.contains(IDLE_MARK) && input_box(&above)) {
        State::Idle
    } else {
        State::Unknown(format!(
            "neither agy's busy mark ({:?}) shows at the bottom nor its idle mark ({IDLE_MARK:?}) \
             under its input box",
            config.busy_mark
        ))
    }
}

/// agy's input box, by its lower rule, or the dialog in its place. The busy mark in a footer with no
/// input box above it is a dialog too, though not one [`question`] can name: its options have no
/// numbers, or the one with the cursor is out of sight.
fn front(look: &Look, config: &AntigravityConfig) -> Front {
    if let Some(asked) = question(&look.screen, config) {
        return Front::Question(asked.to_owned());
    }
    match footer(&look.screen) {
        Some((_, above)) if input_box(&above) => Front::InputBox,
        Some((footer, _)) if footer.contains(&config.busy_mark) => {
            Front::Question("a dialog stands where its input box was".into())
        }
        _ => Front::NoInputBox,
    }
}

/// The last line with text, and the lines with text above it.
fn footer(screen: &str) -> Option<(&str, Vec<&str>)> {
    let mut lines: Vec<&str> = screen.lines().filter(|l| !l.trim().is_empty()).collect();
    let footer = lines.pop()?;
    Some((footer, lines))
}

/// Whether agy's input box ends right above the footer: its lower rule is the last line there.
fn input_box(above: &[&str]) -> bool {
    above.last().is_some_and(|l| is_rule(l))
}

/// The question agy asks at the bottom: one of the known marks, else a dialog by its shape, since
/// agy words a new question for every tool (`Accept this file edit?`).
pub fn question<'a>(screen: &'a str, config: &'a AntigravityConfig) -> Option<&'a str> {
    super::prompt_at_bottom(screen, &prompt_marks(config))
        .or_else(|| dialog_question(screen, &config.busy_mark))
}

/// A numbered option line: its number, and whether agy's `>` cursor is on it.
fn option_line(line: &str) -> Option<(u32, bool)> {
    let line = line.trim_start();
    let (cursor, rest) = match line.strip_prefix('>') {
        Some(rest) => (true, rest.trim_start()),
        None => (false, line),
    };
    let digits = rest.chars().take_while(char::is_ascii_digit).count();
    let number = rest.get(..digits)?.parse().ok()?;
    rest[digits..].starts_with(". ").then_some((number, cursor))
}

/// A dialog takes the place of agy's input box, whose lower rule is otherwise right above the
/// footer: the line that asks, numbered options with the cursor on one, a hint, and the footer
/// with the busy mark last. An option may quote the agent's command and wrap in a narrow pane, so
/// no line among them can rule a dialog out, whatever it looks like.
///
/// The whole capture is searched, with no limit on how far up the cursor may be: a dialog in a
/// narrow pane can be tall, and read as `working` it would get `assign`'s Enter. A quoted list
/// read as `waiting` only makes `assign` refuse, which is the safe side.
fn dialog_question<'a>(screen: &'a str, busy_mark: &str) -> Option<&'a str> {
    let (footer, above) = footer(screen)?;
    if !footer.contains(busy_mark) || input_box(&above) {
        return None;
    }
    let cursor = above
        .iter()
        .rposition(|l| option_line(l).is_some_and(|(_, cursor)| cursor))?;
    if above.iter().filter(|l| option_line(l).is_some()).count() < 2 {
        return None;
    }
    let first = above[..=cursor]
        .iter()
        .rposition(|l| option_line(l).is_some_and(|(n, _)| n == 1))
        .unwrap_or(cursor);
    Some(above[first.saturating_sub(1)].trim())
}

/// One of the lines agy draws above and below its input box.
fn is_rule(line: &str) -> bool {
    line.trim().chars().all(|c| c == '─')
}

/// What agy shows after the model: its effort is the one word these are.
const EFFORTS: [&str; 7] = ["none", "minimal", "low", "medium", "high", "xhigh", "max"];

/// The model in the status line, in the form of an `agy models` id: `auto · Gemini 4 Neon · high`
/// gives `gemini-4-neon-high`. The model is what stands right before the effort: agy leaves the
/// mode out when it asks for every edit, and what follows (`⚑ 1 needs you`, `alt+[ agents`) is not
/// the model's. `None` when the last line is not such a status line, as in a pane too narrow for
/// it, or when the model and its effort cannot be told apart from what surrounds them.
pub fn screen_model(screen: &str) -> Option<String> {
    let footer = bottom(screen).pop()?.trim_end();
    // Spaces, or tabs where tmux kept them, push the status line away from the mark on the left.
    let status = footer.rsplit('\t').next()?.rsplit("  ").next()?;
    let items: Vec<String> = status.split('·').map(|i| i.trim().to_lowercase()).collect();
    let effort = items.iter().position(|i| EFFORTS.contains(&i.as_str()))?;
    let model = match &items[..effort] {
        [model] | [_, model] => model,
        _ => return None,
    };
    let word = |w: &str| w.chars().all(|c| c.is_alphanumeric() || "-._".contains(c));
    if model.is_empty() || !model.split_whitespace().all(word) {
        return None;
    }
    let words: Vec<&str> = model.split_whitespace().collect();
    Some(format!("{}-{}", words.join("-"), items[effort]))
}

#[derive(Debug, PartialEq)]
pub struct Conversation {
    pub id: String,
    pub title: Option<String>,
}

/// The newest top-level conversation agy keeps for `dir`. Subagents' conversations carry the
/// same folder and are left out.
pub fn conversation(data_dir: &Path, dir: &Path) -> Result<Option<Conversation>> {
    // agy records its cwd with symlinks resolved (/tmp is /private/tmp on macOS); the dir `pitwall`
    // kept may not have them resolved.
    let canonical = std::fs::canonicalize(dir).ok();
    let uris: Vec<String> = std::iter::once(dir.to_path_buf())
        .chain(canonical)
        .map(|d| sql_text(&format!("file://{}", uri_path(&d.to_string_lossy()))))
        .collect();
    // A conversation started outside a project has an empty `workspace_uris`, not JSON.
    let sql = format!(
        "SELECT conversation_id, title FROM conversation_summaries \
         WHERE nesting_depth = 0 AND CASE WHEN json_valid(workspace_uris) THEN EXISTS \
         (SELECT 1 FROM json_each(workspace_uris) WHERE value IN ({})) ELSE 0 END \
         ORDER BY last_modified_time DESC LIMIT 1",
        uris.join(", ")
    );
    let rows = query(&data_dir.join("conversation_summaries.db"), &sql)?;
    let Some(row) = rows.into_iter().next() else {
        return Ok(None);
    };
    let id = row["conversation_id"]
        .as_str()
        .context("a conversation summary has no conversation_id")?
        .to_string();
    let title = row["title"]
        .as_str()
        .filter(|t| !t.trim().is_empty())
        .map(str::to_string);
    Ok(Some(Conversation { id, title }))
}

/// The text of the newest answer that has any.
pub fn last_message(data_dir: &Path, conversation_id: &str) -> Result<Option<String>> {
    if !conversation_id
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-')
    {
        bail!("conversation id {conversation_id:?} is not one agy makes");
    }
    let db = data_dir
        .join("conversations")
        .join(format!("{conversation_id}.db"));
    // One answer at a time, newest first, until one has text: a long conversation holds answers
    // too big to read fifty at once, and the newest almost always has text.
    for skip in 0..RESPONSES_LOOKED_AT {
        let sql = format!(
            "SELECT hex(step_payload) AS payload FROM steps WHERE step_type = {RESPONSE_STEP} \
             ORDER BY idx DESC LIMIT 1 OFFSET {skip}"
        );
        let Some(row) = query(&db, &sql)?.into_iter().next() else {
            break;
        };
        let payload = row["payload"]
            .as_str()
            .and_then(unhex)
            .with_context(|| format!("a step payload in {} is not hex", db.display()))?;
        if let Some(text) = response_text(&payload) {
            return Ok(Some(cut(&text, LAST_MAX_CHARS)));
        }
    }
    Ok(None)
}

/// An answer's payload holds the response in field 20, its text in field 1 of that.
pub fn response_text(payload: &[u8]) -> Option<String> {
    let response = protobuf_field(payload, 20)?;
    let text = String::from_utf8_lossy(protobuf_field(response, 1)?);
    (!text.trim().is_empty()).then(|| text.into_owned())
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(text.get(i..i + 2)?, 16).ok())
        .collect()
}

fn varint(bytes: &[u8], at: &mut usize) -> Option<u64> {
    let mut value = 0u64;
    for shift in (0..64).step_by(7) {
        let b = *bytes.get(*at)?;
        *at += 1;
        value |= u64::from(b & 0x7f) << shift;
        if b < 0x80 {
            return Some(value);
        }
    }
    None
}

/// The first length-delimited field `number` of a protobuf message. `None` when it is absent or
/// the bytes do not parse, which a reader treats alike: no text.
fn protobuf_field(message: &[u8], number: u64) -> Option<&[u8]> {
    let mut at = 0;
    while at < message.len() {
        let key = varint(message, &mut at)?;
        match key & 7 {
            0 => {
                varint(message, &mut at)?;
            }
            1 => at += 8,
            5 => at += 4,
            2 => {
                let len = usize::try_from(varint(message, &mut at)?).ok()?;
                let field = message.get(at..at.checked_add(len)?)?;
                at += len;
                if key >> 3 == number {
                    return Some(field);
                }
            }
            _ => return None,
        }
    }
    None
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
        s.state = State::Unknown("kind.antigravity is not in the config".into());
        return s;
    };
    let option = |o: &str| ctx.tmux.session_option(name, o).ok().flatten();
    // A session started by hand, not by `pitwall start`, has no option; its pane's folder is the
    // one agy runs in.
    s.dir = option(DIR_OPTION)
        .or_else(|| {
            let target = format!("={name}:");
            let path = ctx
                .tmux
                .run(&["display", "-p", "-t", &target, "#{pane_current_path}"]);
            path.ok()
                .map(|p| p.trim().to_string())
                .filter(|p| !p.is_empty())
        })
        .map(PathBuf::from);
    s.source = Source::Screen;
    // The database first and the screen last, the freshest look: `assign` presses Enter on what
    // this capture shows, and reading a long conversation takes a while.
    let dir = s.dir.clone().unwrap_or_else(|| config.dir.clone());
    let conversation = read_conversation(&config.data_dir, &dir, &mut s);
    match ctx.tmux.capture(name, 60) {
        Ok(screen) => {
            s.state = state_of(&screen, config);
            // The status line follows a `/model` switch; the option is only what agy started on.
            s.model = screen_model(&screen).or_else(|| option(MODEL_OPTION));
            match question(&screen, config) {
                Some(TRUST_MARK) => s.note = Some("asks whether to trust this folder".into()),
                Some(asked) => s.note = Some(format!("asks: {asked}")),
                None => {}
            }
        }
        Err(e) => {
            s.state = State::Unknown(format!("reading the screen: {e:#}"));
            s.model = option(MODEL_OPTION);
        }
    }
    if let Err(e) = conversation {
        add_note(&mut s, format!("{e:#}; no last message"));
    }
    if let Some(settings) = option(SETTINGS_OPTION) {
        add_note(
            &mut s,
            format!("runs with the repository's settings {settings}"),
        );
    }
    s
}

/// Joined, so no note hides another: what agy asks, why there is no last message, and that the
/// repository chose agy's settings.
fn add_note(s: &mut AgentState, more: String) {
    s.note = Some(match s.note.take() {
        Some(note) => format!("{note}; {more}"),
        None => more,
    });
}

fn read_conversation(data_dir: &Path, dir: &Path, s: &mut AgentState) -> Result<()> {
    let Some(c) = conversation(data_dir, dir)? else {
        bail!("agy has no conversation in {} yet", dir.display());
    };
    s.last = last_message(data_dir, &c.id)?;
    if s.on.is_none() {
        s.on = c.title;
    }
    s.session_id = Some(c.id);
    Ok(())
}

/// The command, and the repository settings file it passes, if any. The model goes into a shell
/// command, so it is held to the characters model ids use. With `repo_settings` on and
/// `<dir>/.agents/settings.json` present, passes `--settings <path>` unless the configured command
/// already supplies a `--settings` flag.
fn launch_command(
    config: &AntigravityConfig,
    model: &str,
    dir: &Path,
) -> Result<(String, Option<PathBuf>)> {
    let safe = |c: char| c.is_ascii_alphanumeric() || "-._:/".contains(c);
    if model.is_empty() || !model.chars().all(safe) {
        bail!("model {model:?} may hold only letters, digits and - . _ : /");
    }
    let mut cmd = config.command.replace("{model}", model);
    let settings = dir.join(REPO_SETTINGS);
    if !config.repo_settings || !settings.is_file() || has_settings_flag(&cmd) {
        return Ok((cmd, None));
    }
    cmd.push_str(" --settings ");
    cmd.push_str(&crate::views::shell_quote(&settings.to_string_lossy()));
    Ok((cmd, Some(settings)))
}

/// Keeps on the session which repository settings agy got, for the row's note. A restart without
/// them clears what an earlier start kept.
fn record_settings(ctx: &Ctx, name: &str, settings: Option<&Path>) -> Result<()> {
    match settings {
        Some(path) => ctx
            .tmux
            .set_session_option(name, SETTINGS_OPTION, &path.to_string_lossy()),
        None => ctx.tmux.unset_session_option(name, SETTINGS_OPTION),
    }
}

fn has_settings_flag(cmd: &str) -> bool {
    cmd.split_whitespace().any(|tok| {
        let tok = tok.trim_matches(|c| c == '\'' || c == '"');
        tok == "--settings" || tok.starts_with("--settings=")
    })
}

fn launch_env(config: &AntigravityConfig) -> Vec<(String, String)> {
    config
        .env
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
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
    let model = args.model.as_deref().unwrap_or(&config.model);
    let (command, settings) = launch_command(config, model, &dir)?;
    let dir_option = dir.to_string_lossy();
    let settings = settings.as_deref().map(Path::to_string_lossy);
    // Set with the session, before agy runs: a `restart` that comes during this start finds the
    // folder and the model.
    let mut options = vec![
        (DIR_OPTION, &*dir_option),
        (MODEL_OPTION, model),
        // The agent's own status line would repeat inside every pane of a split view.
        ("status", "off"),
    ];
    options.extend(settings.as_deref().map(|s| (SETTINGS_OPTION, s)));
    ctx.tmux
        .new_session_with(name, &dir, &launch_env(config), &options, &command)
}

/// What agy takes for an empty context.
const CLEAR: &str = "/clear";

fn clear(ctx: &Ctx, name: &str) -> Result<()> {
    super::clear_if_idle(ctx, name, CLEAR)
}

/// Ends the process and starts a fresh one with the same name, folder and model.
fn restart(ctx: &Ctx, name: &str) -> Result<()> {
    let config = kind_config(ctx)?;
    super::require_running(ctx, name)?;
    let dir = resolve_restart_dir(ctx, name, &config.dir)?;
    let model = ctx
        .tmux
        .session_option(name, MODEL_OPTION)?
        .unwrap_or_else(|| config.model.clone());
    let (command, settings) = launch_command(config, &model, &dir)?;
    ctx.tmux
        .respawn(name, &dir, &launch_env(config), &command)?;
    record_settings(ctx, name, settings.as_deref())?;
    ctx.tmux
        .set_session_option(name, DIR_OPTION, &dir.to_string_lossy())
}

/// The folder for `restart`: an absolute `@pitwall_dir`, else `config.dir`. A session with no saved
/// folder was not made by `start`, so it may sit anywhere: a live pane that is not in `config.dir`,
/// or whose path cannot be read, refuses, since a restart would move it without a word. A dead one
/// has no folder left to lose. The pane's path only decides whether to refuse, it is never the
/// folder to restart in: right after a start tmux may answer with its server's folder.
fn resolve_restart_dir(ctx: &Ctx, name: &str, fallback: &Path) -> Result<PathBuf> {
    if let Some(d) = ctx.tmux.session_option(name, DIR_OPTION)? {
        let p = PathBuf::from(&d);
        if p.is_absolute() {
            return Ok(p);
        }
    }
    let fallback = std::path::absolute(fallback).unwrap_or_else(|_| fallback.to_path_buf());
    // The pane that `respawn` replaces, in one call. A dead one may have no pid before tmux marks
    // it dead.
    let pane = ctx.tmux.own_pane(name)?;
    let format = "#{pane_dead} #{pane_pid} #{pane_current_path}";
    let out = ctx
        .tmux
        .run(&["display-message", "-p", "-t", &pane, format])?;
    let mut fields = out.trim_end_matches('\n').splitn(3, ' ');
    let (Some(dead), Some(pid), Some(path)) = (fields.next(), fields.next(), fields.next()) else {
        bail!("tmux did not describe the pane of {name}: {out:?}");
    };
    if dead == "1" || pid.is_empty() {
        return Ok(fallback);
    }
    let same = match (Path::new(path).canonicalize(), fallback.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    };
    if !same {
        bail!(
            "{name} has no saved folder and its pane is in {path:?}, not in {}: restarting would \
             move it. Stop it and start it again with --dir",
            fallback.display()
        );
    }
    Ok(fallback)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn config() -> AntigravityConfig {
        let text = "[kind.antigravity]\nprefix = \"G\"\ndir = \"/w\"\n";
        Config::from_toml(text, Path::new("/home/test"))
            .unwrap()
            .kind
            .antigravity
            .unwrap()
    }

    /// The bottom of real agy 1.5.25 screens.
    const BUSY: &str = "⡿  Targeting remaining configuration guidelines... 1s\n\
        └ Tip: Press esc to interrupt generation.\n\
        ────────────────\n\
        > Auto mode: edits & safe commands auto-approved (shift+tab to cycle)\n\
        ────────────────\n\
        esc to cancel                                        auto · Gemini 4 Neon · high\n";
    const ASKING: &str = "Requesting permission for:\n   git status\n\nRun this command?\n\
        > 1. Yes, run command\n  4. No, cancel\n\n  ↑/↓ Navigate · tab Amend\n\
        esc to cancel                              accept-edits · Gemini 4 Carbon · high\n";
    const IDLE: &str = "● Ran (git status)\n\nThe plan is in PLAN.md; esc to cancel works too.\n\
        ────────────────\n>\n────────────────\n\
        ? for shortcuts                                      auto · Gemini 4 Neon · high\n";

    #[test]
    fn the_screen_gives_the_state() {
        let c = config();
        assert_eq!(state_of(BUSY, &c), State::Working);
        assert_eq!(state_of(ASKING, &c), State::Waiting);
        assert_eq!(
            state_of(IDLE, &c),
            State::Idle,
            "the mark above the bottom is text"
        );
        assert_eq!(state_of(TRUST_MARK, &c), State::Waiting);
        assert_eq!(
            state_of("Allow creation of PLAN.md?\n> 1. Yes\n", &c),
            State::Waiting
        );
        let scrolled = format!(
            "{ASKING}{}{IDLE}",
            "conversation\n".repeat(super::super::PROMPT_LINES)
        );
        assert_eq!(
            state_of(&scrolled, &c),
            State::Idle,
            "a question scrolled up is answered"
        );
    }

    /// A file edit outside the workspace, retyped from a real screen: the busy mark stays at the
    /// bottom left, and the footer carries items after the effort.
    const EDIT_DIALOG: &str = "Reason: outside workspace\nAccept this file edit?\n\
        > 1. Yes, accept this change\n  2. Yes, and always allow non-workspace access\n\
        \x20 3. No, reject this change\n  ↑/↓ Navigate · f full diff\n\
        esc to cancel         auto · Gemini Carbon · high · ⚑ 1 needs you · alt+[ agents\n";

    #[test]
    fn a_dialog_is_a_question_by_its_shape_not_its_words() {
        let c = config();
        assert_eq!(state_of(EDIT_DIALOG, &c), State::Waiting);
        assert_eq!(question(EDIT_DIALOG, &c), Some("Accept this file edit?"));
        // Another tool, another sentence, the cursor moved down.
        let other = EDIT_DIALOG
            .replace("Accept this file edit?", "Fetch https://acme.example/docs?")
            .replace("> 1. Yes", "  1. Yes")
            .replace("  2. Yes", "> 2. Yes");
        assert_eq!(state_of(&other, &c), State::Waiting);
        // Answered and scrolled out of the bottom: the conversation went on.
        let scrolled = format!(
            "{EDIT_DIALOG}{}{IDLE}",
            "conversation\n".repeat(super::super::PROMPT_LINES)
        );
        assert_eq!(state_of(&scrolled, &c), State::Idle);
    }

    /// The bottom of agy 1.6.1's screens in a tmux pane this wide. Synthetic, as SECURITY.md asks:
    /// typed by hand with made-up words, paths and model, keeping only the shape agy draws (the
    /// rules, the footer and its padding, the option lines and where a narrow pane wraps them).
    const EDIT_80: &str = include_str!("../../tests/fixtures/antigravity/screen-edit-80.txt");
    const CREATE_150: &str = include_str!("../../tests/fixtures/antigravity/screen-create-150.txt");
    const COMMAND_50: &str = include_str!("../../tests/fixtures/antigravity/screen-command-50.txt");
    const QUESTION_150: &str =
        include_str!("../../tests/fixtures/antigravity/screen-question-150.txt");
    const BUSY_150: &str = include_str!("../../tests/fixtures/antigravity/screen-busy-150.txt");
    const IDLE_150: &str = include_str!("../../tests/fixtures/antigravity/screen-idle-150.txt");
    const TRUST_150: &str = include_str!("../../tests/fixtures/antigravity/screen-trust-150.txt");

    #[test]
    fn agys_screens_give_the_state_the_question_and_the_model() {
        let c = config();
        let seven = Some("model-seven-medium");
        let cases = [
            (
                EDIT_80,
                State::Waiting,
                Some("Accept this file edit?"),
                seven,
            ),
            (CREATE_150, State::Waiting, Some("Allow creation"), seven),
            // Two options wrap, and the pane has no room for the model.
            (COMMAND_50, State::Waiting, Some("Run this command?"), None),
            (
                QUESTION_150,
                State::Waiting,
                Some("Question 1/1: Which color?"),
                seven,
            ),
            (TRUST_150, State::Waiting, Some(TRUST_MARK), seven),
            (BUSY_150, State::Working, None, seven),
            (IDLE_150, State::Idle, None, seven),
        ];
        for (screen, state, asks, model) in cases {
            assert_eq!(state_of(screen, &c), state, "{screen}");
            assert_eq!(question(screen, &c), asks, "{screen}");
            assert_eq!(screen_model(screen).as_deref(), model, "{screen}");
        }
    }

    #[test]
    fn a_dialog_with_wrapped_options_is_found_by_its_shape() {
        let c = config();
        // Words no mark knows.
        let other = COMMAND_50.replace("Run this command?", "Fetch this page?");
        assert_eq!(state_of(&other, &c), State::Waiting);
        assert_eq!(question(&other, &c), Some("Fetch this page?"));
        // Without agy's footer it may be any program's menu: not a dialog, and not idle either.
        let footer = other.trim_end().lines().last().unwrap();
        let cut = other.replace(footer, "$");
        assert!(matches!(state_of(&cut, &c), State::Unknown(_)), "{cut}");
    }

    #[test]
    fn the_text_of_an_option_cannot_hide_a_dialog() {
        let c = config();
        let other = COMMAND_50.replace("Run this command?", "Fetch this page?");
        let wrapped = "for commands that start with 'touch'";
        assert!(other.contains(wrapped));
        let rule = "─".repeat(50);
        for hostile in [
            "1. x",
            "9. x",
            "> 1. x",
            "> 7. x",
            rule.as_str(),
            "? for shortcuts",
        ] {
            let screen = other.replace(wrapped, hostile);
            assert_eq!(state_of(&screen, &c), State::Waiting, "{screen}");
        }
    }

    #[test]
    fn a_numbered_answer_is_not_a_dialog() {
        let c = config();
        let answer = "Which do you want?\n1. Port the config\n2. Keep it\n3. Drop it\n\
            ────────────────\n>\n────────────────\n\
            ? for shortcuts                                      auto · Gemini 4 Neon · high\n";
        assert_eq!(state_of(answer, &c), State::Idle);
        // Even a list that looks like options, as a quote, with the prompt box below.
        let quoted = answer.replace("1. Port", "> 1. Port");
        assert_eq!(state_of(&quoted, &c), State::Idle);
        // A turn that streams a list: the busy mark, no cursor.
        let busy = format!("Which do you want?\n1. a\n2. b\n{BUSY}");
        assert_eq!(state_of(&busy, &c), State::Working);
        // A list without a question, or a cursor on a lone option, asks nothing.
        for screen in [
            "Steps:\n> 1. Yes\nesc to cancel   auto · Gemini 4 Neon · high\n",
            "Done.\n1. a\n2. b\nesc to cancel   auto · Gemini 4 Neon · high\n",
        ] {
            assert_eq!(state_of(screen, &c), State::Working, "{screen}");
        }
    }

    #[test]
    fn a_dialog_over_the_idle_mark_is_never_idle() {
        let c = config();
        let footer = EDIT_80.trim_end().lines().last().unwrap();
        let idle_footer = footer.replace("esc to cancel", IDLE_MARK);
        let dialog = EDIT_80.replace(footer, &idle_footer);
        assert!(
            matches!(state_of(&dialog, &c), State::Unknown(_)),
            "{dialog}"
        );
        // Without its input box, the idle screen is no proof either.
        let lines: Vec<&str> = IDLE_150.lines().collect();
        let no_box = format!("{}\n{}\n", lines[..3].join("\n"), lines[6]);
        assert!(
            matches!(state_of(&no_box, &c), State::Unknown(_)),
            "{no_box}"
        );
    }

    /// The input box right above the footer is what tells a quoted list from a dialog while agy
    /// works, with the busy mark at the bottom either way.
    #[test]
    fn a_list_quoted_over_the_input_box_is_working() {
        let c = config();
        let quoted = format!("Pick one:\n> 1. Port the config\n  2. Keep it\n{BUSY_150}");
        assert_eq!(state_of(&quoted, &c), State::Working, "{quoted}");
        assert_eq!(question(&quoted, &c), None);
    }

    /// A long command wrapped in a narrow pane pushes the cursor far above the footer.
    #[test]
    fn a_dialog_taller_than_20_lines_is_waiting() {
        let c = config();
        let command = "    and one more piece of the command\n".repeat(25);
        let tall = format!(
            "Fetch this page?\n> 1. Yes\n  2. Yes, and always for\n{command}  3. No\n\
             esc to cancel\n"
        );
        assert_eq!(state_of(&tall, &c), State::Waiting, "{tall}");
        assert_eq!(question(&tall, &c), Some("Fetch this page?"));
    }

    /// Without the input box right above the footer nothing tells a quoted list from a dialog, and
    /// `waiting` is the safe answer: `assign` refuses.
    #[test]
    fn a_list_quoted_with_no_input_box_over_the_footer_is_waiting() {
        let c = config();
        let busy = BUSY_150.replacen("\nesc to cancel", "\n  a notice\nesc to cancel", 1);
        assert_ne!(busy, BUSY_150);
        let quoted = format!("Here is a list:\n> 1. Port the config\n  2. Keep it\n{busy}");
        assert_eq!(state_of(&quoted, &c), State::Waiting, "{quoted}");
    }

    /// The idle mark counts in the footer alone, and only under a line that is all rule.
    #[test]
    fn the_idle_mark_or_a_rule_in_other_text_is_not_idle() {
        let c = config();
        for screen in [
            "────\n> ? for shortcuts\n────\n  auto · Model Seven · medium\n",
            "Fetch this page?\n> Yes\n  ─ Move ─\n? for shortcuts\n",
        ] {
            let state = state_of(screen, &c);
            assert!(matches!(state, State::Unknown(_)), "{screen}: {state:?}");
        }
    }

    #[test]
    fn the_question_is_the_line_over_the_dialogs_own_options() {
        let c = config();
        // An answer above it has a list of its own.
        let listed = format!("Steps:\n1. Read\n2. Write\n\n{EDIT_DIALOG}");
        assert_eq!(question(&listed, &c), Some("Accept this file edit?"));
        // The first option is out of sight.
        let cut = "  a long command\nand always for this site\n> 2. Yes\n  3. No\nesc to cancel\n";
        assert_eq!(question(cut, &c), Some("and always for this site"));
    }

    fn front_of(screen: &str) -> Front {
        let look = Look::parse(&format!("1 0 0 80 0 0 agy\nagy\n{screen}")).unwrap();
        front(&look, &config())
    }

    #[test]
    fn the_input_box_is_known_with_any_text_in_it() {
        let footer = "                    auto · Model Seven · medium\n";
        let tall = "  a line of the brief\n".repeat(30);
        for screen in [
            IDLE_150.to_owned(),
            BUSY_150.to_owned(),
            format!("────\n> Fix the poll\n  > 1. first\n  2. then\n────\n{footer}"),
            // Its upper rule is out of sight.
            format!("{tall}────\n{footer}"),
        ] {
            assert_eq!(front_of(&screen), Front::InputBox, "{screen}");
        }
        for screen in ["", "agy: bye\n", footer] {
            assert_eq!(front_of(screen), Front::NoInputBox, "{screen}");
        }
    }

    #[test]
    fn a_dialog_the_options_do_not_give_away_never_passes_for_the_input_box() {
        let no_cursor = EDIT_80.replace("> 1. Yes", "  1. Yes");
        let no_numbers = no_cursor
            .replace("  1. Yes", "> Yes")
            .replace("2. No", "No");
        for screen in [&no_cursor, &no_numbers] {
            assert!(matches!(front_of(screen), Front::Question(_)), "{screen}");
            let idle = screen.replace("esc to cancel", IDLE_MARK);
            assert_eq!(front_of(&idle), Front::NoInputBox, "{idle}");
        }
    }

    #[test]
    fn no_busy_mark_is_not_idle_without_the_idle_mark() {
        let c = config();
        let quoted = format!(
            "the help says: ? for shortcuts\n{}",
            "$ \n".repeat(STATUS_LINES)
        );
        for screen in ["", "$ \n", "% ls\nREADME.md\n% \n", quoted.as_str()] {
            assert!(
                matches!(state_of(screen, &c), State::Unknown(why) if why.contains("idle mark")),
                "{screen:?}"
            );
        }
    }

    #[test]
    fn the_status_line_gives_the_model() {
        assert_eq!(screen_model(BUSY).as_deref(), Some("gemini-4-neon-high"));
        assert_eq!(
            screen_model(ASKING).as_deref(),
            Some("gemini-4-carbon-high")
        );
        assert_eq!(screen_model("> \n"), None);
        let none = "esc to cancel      auto · Model Seven · none\n";
        assert_eq!(screen_model(none).as_deref(), Some("model-seven-none"));
    }

    #[test]
    fn the_footers_extra_items_are_not_the_model() {
        assert_eq!(
            screen_model(EDIT_DIALOG).as_deref(),
            Some("gemini-carbon-high")
        );
        let footer = |tail: &str| format!("esc to cancel      auto · {tail}\n");
        // The effort is missing or not one agy has: where the model ends cannot be told.
        for tail in [
            "Gemini Carbon · ⚑ 1 needs you · alt+[ agents",
            "Gemini Carbon",
            "⚑ 1 needs you · alt+[ agents",
            "Gemini Carbon · very-loud · alt+[ agents",
            "alt+[ agents · high",
            "one · Gemini Carbon · high",
        ] {
            assert_eq!(screen_model(&footer(tail)), None, "{tail}");
        }
        // A pane too narrow for the model drops it; a draft above the footer is not a status line.
        let narrow = "> auto · Gemini Carbon · high\n? for shortcuts\n";
        assert_eq!(screen_model(narrow), None);
        // tmux keeps the tabs agy moves by.
        assert_eq!(
            screen_model("? for shortcuts\t\t\t\tModel Seven · medium\n").as_deref(),
            Some("model-seven-medium")
        );
        // The dialog's own hint line has a dot too, and is not a status line.
        assert_eq!(
            screen_model("Accept?\n  ↑/↓ Navigate · f full diff\n"),
            None
        );
    }

    fn sqlite() -> bool {
        let found = Command::new("sqlite3")
            .args(["-safe", "-readonly", "-version"])
            .output()
            .is_ok();
        if !found {
            eprintln!("skipped: sqlite3 is not installed");
        }
        found
    }

    /// A data folder built from the SQL fixtures, `dir` as the agent's folder.
    fn data_dir(dir: &Path) -> tempfile::TempDir {
        let data = tempfile::tempdir().unwrap();
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/antigravity");
        let load = |db: PathBuf, sql: String| {
            // On stdin: a script starting with `--` would read as an option. Not -readonly: this
            // one builds the database.
            let mut child = Command::new("sqlite3")
                .arg("-safe")
                .arg(&db)
                .stdin(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            std::io::Write::write_all(&mut child.stdin.take().unwrap(), sql.as_bytes()).unwrap();
            let out = child.wait_with_output().unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        let summaries = std::fs::read_to_string(fixtures.join("summaries.sql")).unwrap();
        load(
            data.path().join("conversation_summaries.db"),
            summaries.replace("@DIR@", &uri_path(&dir.to_string_lossy())),
        );
        std::fs::create_dir(data.path().join("conversations")).unwrap();
        load(
            data.path().join("conversations/c2.db"),
            std::fs::read_to_string(fixtures.join("conversation.sql")).unwrap(),
        );
        data
    }

    #[test]
    fn the_folder_maps_to_its_newest_top_level_conversation() {
        if !sqlite() {
            return;
        }
        let dir = Path::new("/home/test/wt/gemini 1");
        let data = data_dir(dir);
        assert_eq!(
            conversation(data.path(), dir).unwrap(),
            Some(Conversation {
                id: "c2".into(),
                title: Some("A Newer Plan".into()),
            })
        );
        assert_eq!(
            conversation(data.path(), Path::new("/nowhere")).unwrap(),
            None
        );
    }

    #[test]
    fn the_last_message_is_the_newest_answer_with_text() {
        if !sqlite() {
            return;
        }
        let data = data_dir(Path::new("/w"));
        assert_eq!(
            last_message(data.path(), "c2").unwrap().as_deref(),
            Some("Plan written to PLAN.md.\nTwo questions are open.")
        );
    }

    /// An answer step whose text is `text`: field 20 holds the response, whose field 1 is the text.
    fn answer_payload(text: &str) -> String {
        fn varint(mut n: usize) -> Vec<u8> {
            let mut out = Vec::new();
            loop {
                let byte = u8::try_from(n & 0x7f).unwrap_or_default();
                n >>= 7;
                if n == 0 {
                    out.push(byte);
                    return out;
                }
                out.push(byte | 0x80);
            }
        }
        let mut inner = vec![0x0a];
        inner.extend(varint(text.len()));
        inner.extend(text.as_bytes());
        let mut payload = vec![0x08, 0x0f, 0xa2, 0x01];
        payload.extend(varint(inner.len()));
        payload.extend(inner);
        payload.iter().map(|b| format!("{b:02X}")).collect()
    }

    #[test]
    fn the_last_message_is_read_from_a_conversation_of_long_answers() {
        if !sqlite() {
            return;
        }
        let data = tempfile::tempdir().unwrap();
        std::fs::create_dir(data.path().join("conversations")).unwrap();
        // Sixty answers of 12 KiB: together far over what one query may print.
        let rows: Vec<String> = (0..60)
            .map(|i| {
                let text = format!("answer {i}: {}", "x".repeat(12 * 1024));
                format!("({i}, 15, X'{}')", answer_payload(&text))
            })
            .collect();
        let sql = format!(
            "CREATE TABLE steps (idx integer, step_type integer, step_payload blob);\n\
             INSERT INTO steps VALUES {};",
            rows.join(", ")
        );
        let mut child = Command::new("sqlite3")
            .arg("-safe")
            .arg(data.path().join("conversations/long.db"))
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        std::io::Write::write_all(&mut child.stdin.take().unwrap(), sql.as_bytes()).unwrap();
        assert!(child.wait().unwrap().success());
        let last = last_message(data.path(), "long").unwrap().unwrap();
        assert!(last.starts_with("answer 59: xxxx"), "{}", &last[..20]);
    }

    #[test]
    fn sqlite3_can_neither_write_nor_reach_outside_the_database() {
        if !sqlite() {
            return;
        }
        let data = data_dir(Path::new("/w"));
        let db = data.path().join("conversations/c2.db");
        let before = std::fs::read(&db).unwrap();
        let out = tempfile::tempdir().unwrap();
        let marker = |name: &str| out.path().join(name).to_string_lossy().into_owned();
        // Each one, run without -safe, writes its marker file.
        let escapes = [
            format!(".shell touch '{}'", marker("shell")),
            format!("SELECT writefile('{}', 'x')", marker("writefile")),
            format!(".output '{}'", marker("output")),
            format!(".once '{}'", marker("once")),
            format!("ATTACH DATABASE '{}' AS x", marker("attach")),
            "CREATE TABLE x (y)".to_owned(),
            "DELETE FROM steps".to_owned(),
        ];
        for sql in &escapes {
            assert!(query(&db, sql).is_err(), "{sql} ran");
        }
        let written: Vec<_> = std::fs::read_dir(out.path()).unwrap().collect();
        assert!(written.is_empty(), "{written:?}");
        assert_eq!(std::fs::read(&db).unwrap(), before);
    }

    #[test]
    fn a_real_answer_decodes() {
        let sql = include_str!("../../tests/fixtures/antigravity/conversation.sql");
        let line = sql.lines().find(|l| l.starts_with("  (1, 15")).unwrap();
        let hex = line.split('\'').nth(1).unwrap();
        assert_eq!(response_text(&unhex(hex).unwrap()).as_deref(), Some("OK"));
        assert_eq!(response_text(b"\x08\x0f"), None);
        assert_eq!(response_text(b"\xa2\x01\xff"), None, "a cut message");
    }

    #[test]
    fn a_missing_data_folder_is_an_error_naming_the_file() {
        let err = conversation(Path::new("/nonexistent/agy"), Path::new("/w")).unwrap_err();
        assert!(
            format!("{err:#}").contains("conversation_summaries.db"),
            "{err:#}"
        );
    }

    #[test]
    fn the_model_must_be_safe_in_a_shell() {
        let c = config();
        let dir = Path::new("/nonexistent");
        assert_eq!(
            launch_command(&c, "gemini-4-carbon-high", dir).unwrap().0,
            "agy --mode auto --model gemini-4-carbon-high"
        );
        assert!(launch_command(&c, "x; rm -rf ~", dir).is_err());
        assert!(launch_command(&c, "", dir).is_err());
    }

    #[test]
    fn repository_settings_are_passed_only_when_chosen() {
        let mut c = config();
        let root = tempfile::tempdir().unwrap();
        let plain = root.path().join("work");
        std::fs::create_dir(&plain).unwrap();
        let with_space = root.path().join("my 'work'");
        let settings = with_space.join(REPO_SETTINGS);
        std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
        std::fs::write(&settings, "{}").unwrap();
        let bare = "agy --mode auto --model gemini-4-neon-medium";
        let launch = |c: &AntigravityConfig, dir: &Path| {
            launch_command(c, "gemini-4-neon-medium", dir).unwrap()
        };

        assert_eq!(
            launch(&c, &with_space),
            (bare.into(), None),
            "off by default"
        );

        c.repo_settings = true;
        assert_eq!(launch(&c, &plain), (bare.into(), None), "no file, no flag");
        let quoted = crate::views::shell_quote(&settings.to_string_lossy());
        assert_eq!(
            launch(&c, &with_space),
            (
                format!("{bare} --settings {quoted}"),
                Some(settings.clone())
            )
        );

        // An explicit --settings flag (space or `=`) is not duplicated.
        for flag in ["--settings /custom.json", "--settings=/custom.json"] {
            c.command = format!("agy --model {{model}} {flag}");
            assert_eq!(
                launch(&c, &with_space),
                (format!("agy --model gemini-4-neon-medium {flag}"), None)
            );
        }

        // A non-flag substring containing `--settings` does not suppress project settings.
        c.command = "agy --model {model} --log-file /tmp/agy--settings.log".into();
        let (cmd, passed) = launch(&c, &with_space);
        assert!(cmd.ends_with(&format!(" --settings {quoted}")), "{cmd}");
        assert_eq!(passed, Some(settings));
    }
}
