//! opencode agents, one tmux session each.
//!
//! pitwall starts opencode with `--standalone --session <id>` and an id of its own, kept in a tmux
//! option, so the row it reads from opencode's SQLite database is this agent's and no other: two
//! agents in one folder never mix, unlike a match by folder.
//!
//! The state is the database's `session_v2` row plus the screen. Neither is enough alone: a
//! permission request is not in the database, which says a turn runs while it is open; and an
//! opencode that was killed leaves its row running for ever. The database is read through the
//! `sqlite3` CLI (`kinds::sqlite`), with every column named: the same file has a `credential`
//! table, so there is no `SELECT *` here. These are opencode 2.5.1 internals, which a release can
//! change; a column that is missing makes the state fall back to the screen, never to idle.

use std::collections::BTreeMap;
use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::look::{Front, Look};
use super::sqlite::{query, sql_text};
use super::transcript::cut;
use super::{Clear, Ctx, Kind, StartArgs, Table};
use crate::app::{self, APP};
use crate::config::Config;
use crate::launch::SecretEnv;
use crate::state::{AgentState, Cost, Source, State};
use crate::tmux::Pane;

pub const KIND: Kind = Kind {
    name: "opencode",
    tables,
    envs: |c| c.kind.opencode.iter_mut().map(|k| &mut k.env).collect(),
    secret_envs: |c| {
        c.kind
            .opencode
            .iter_mut()
            .map(|k| &mut k.secret_env)
            .collect()
    },
    folders: |c| match &mut c.kind.opencode {
        Some(k) => vec![&mut k.dir, &mut k.data_dir],
        None => Vec::new(),
    },
    folder_keys: &["dir", "data_dir"],
    validate,
    template: TEMPLATE,
    model_help: Some(
        "a `provider/model` for opencode, when its config says `\"model\": \"{env:OPENCODE_MODEL}\"`",
    ),
    effort_help: None,
    prompt_marks: |c| {
        c.kind
            .opencode
            .iter()
            .flat_map(|_| [PERMISSION_MARK, QUESTION_MARK])
            .collect()
    },
    // opencode asked no such question in 2.5.1. Project config and plugins of a cloned
    // repository load without one, which the README says.
    trust_question: None,
    read,
    start,
    clear: Some(clear),
    restart: Some(restart),
    // The prompt's placeholder is the idle mark, used only when the database has no row yet.
    screen_idle_is_proof: true,
    front: |_, look| front(look),
};

/// opencode's own configuration holds `"model": "{env:OPENCODE_MODEL}"`, and pitwall sets this.
const MODEL_ENV: &str = "OPENCODE_MODEL";

/// Kept on the tmux session, so a restart finds them and a read finds its row.
const DIR_OPTION: &str = app::option!("dir");
const MODEL_OPTION: &str = app::option!("model");
const SESSION_OPTION: &str = app::option!("session");

/// What the question about a tool shows. Not in the database.
const PERMISSION_MARK: &str = "Permission required";
/// The question opencode's own tool asks, with a free answer line. Not in the database either.
const QUESTION_MARK: &str = "Type your own answer";
/// At the bottom while a turn runs.
const BUSY_MARK: &str = "esc interrupt";
/// The prompt of a session with no turn yet.
const IDLE_MARK: &str = "Ask anything…";
/// The bottom lines, where the busy mark is. Text above them is the conversation.
const STATUS_LINES: usize = 3;
/// The home screen's prompt sits a few lines above its footer. Further up is conversation, which
/// may quote the placeholder.
const PROMPT_LINES_FROM_BOTTOM: usize = 8;
/// The longest last message kept, for the detail pane.
const LAST_MAX_CHARS: usize = 4000;
/// The longest title read.
const TITLE_MAX_CHARS: usize = 200;

/// One `[kind.opencode]` table.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct OpencodeConfig {
    pub prefix: String,
    /// Where an agent starts unless `--dir` says otherwise.
    pub dir: PathBuf,
    /// opencode's own data folder, which holds `opencode.db`.
    #[serde(default = "default_data_dir")]
    pub data_dir: PathBuf,
    /// `{session}` is replaced by the id pitwall makes for the agent.
    #[serde(default = "default_command")]
    pub command: String,
    /// The default for `--model`: `provider/model`. It reaches opencode as `OPENCODE_MODEL`, which
    /// only does something when opencode's own config says `"model": "{env:OPENCODE_MODEL}"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Extra environment for every agent. Not for secrets: see the README.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// Keys, each as the command that prints it: see `crate::launch`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub secret_env: SecretEnv,
}

/// `--standalone` is a private server for this agent. The default is one background service shared
/// by all, with an environment of its own.
fn default_command() -> String {
    "opencode --standalone --session {session}".into()
}

fn default_data_dir() -> PathBuf {
    PathBuf::from("~/.local/share/opencode")
}

impl OpencodeConfig {
    /// The model goes into the environment, not a shell, but it is shown and kept, so it is held
    /// to the characters model ids use.
    pub fn check_model(model: &str) -> Result<()> {
        let safe = |c: char| c.is_ascii_alphanumeric() || "-._:/".contains(c);
        if model.is_empty() || !model.chars().all(safe) {
            bail!("model {model:?} may hold only letters, digits and - . _ : /");
        }
        Ok(())
    }
}

/// The opencode kind is opt-in, so the template only shows it, commented out.
const TEMPLATE: &str = "
# opencode agents: uncomment to offer them.
# [kind.opencode]
# prefix = \"O\"
# dir = \"/path/to/project\"
# For `--model`, opencode's own config needs the line \"model\": \"{env:OPENCODE_MODEL}\".
# model = \"provider/model\"
";

fn tables(config: &Config) -> Vec<Table<'_>> {
    let table = config.kind.opencode.iter().map(|c| Table {
        name: KIND.name.into(),
        prefix: &c.prefix,
        clear: Some(Clear::NewSession),
        model_in_form: true,
    });
    table.collect()
}

fn validate(config: &Config) -> Result<()> {
    let Some(o) = &config.kind.opencode else {
        return Ok(());
    };
    // Without it every agent would share one conversation, and a read could not tell which is
    // its own.
    if !o.command.contains("{session}") {
        bail!(
            "kind.opencode.command must contain {{session}}, got {:?}",
            o.command
        );
    }
    if let Some(m) = &o.model {
        OpencodeConfig::check_model(m).context("kind.opencode.model")?;
    }
    for (key, set) in [
        ("env", o.env.contains_key(MODEL_ENV)),
        ("secret_env", o.secret_env.contains_key(MODEL_ENV)),
    ] {
        if set {
            bail!(
                "kind.opencode.{key} may not set {MODEL_ENV}: use kind.opencode.model or --model"
            );
        }
    }
    Ok(())
}

fn kind_config(ctx: &Ctx) -> Result<&OpencodeConfig> {
    ctx.config
        .kind
        .opencode
        .as_ref()
        .context("kind.opencode is not in the config")
}

/// `ses_` and 26 lowercase letters and digits, the shape of opencode's own ids. Random so that two
/// agents, and an agent before and after a restart, never share one. `RandomState` is seeded by
/// the system, which is all uniqueness needs here.
fn new_session_id() -> String {
    let hasher = RandomState::new();
    let tail: String = (0..26u64)
        .filter_map(|i| {
            let mut h = hasher.build_hasher();
            h.write_u64(i);
            // Base 36: digits, then lowercase letters.
            char::from_digit(u32::try_from(h.finish() % 36).ok()?, 36)
        })
        .collect();
    format!("ses_{tail}")
}

/// An id is held to opencode's alphabet before it goes into a query: the option it comes from can
/// be set by hand.
fn check_session_id(id: &str) -> Result<()> {
    let ok = id.len() <= 64
        && id.starts_with("ses_")
        && id.len() > 4
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
    if !ok {
        bail!("session id {id:?} is not one opencode makes");
    }
    Ok(())
}

/// The columns of one session row. Named, one by one: this file also has a `credential` table.
fn session_sql(id: &str) -> Result<String> {
    check_session_id(id)?;
    Ok(format!(
        "SELECT time_busy, time_idle, idle_outcome, cost, model, \
         substr(title, 1, {TITLE_MAX_CHARS}) AS title \
         FROM session_v2 WHERE id = {}",
        sql_text(id)
    ))
}

/// The text of the newest answer of the session's last turn: after the newest user message, so a
/// turn that only ran tools does not show an older turn's words, which a «terminado» event would
/// announce again.
fn last_sql(id: &str) -> Result<String> {
    check_session_id(id)?;
    let id = sql_text(id);
    Ok(format!(
        "SELECT substr(json_extract(p.data, '$.text'), 1, {LAST_MAX_CHARS}) AS text \
         FROM session_message m JOIN session_part p ON p.message_id = m.id \
         WHERE m.session_id = {id} AND p.session_id = {id} AND m.type = 'assistant' AND p.type = 'text' \
         AND m.seq > coalesce((SELECT max(u.seq) FROM session_message u \
                               WHERE u.session_id = {id} AND u.type = 'user'), -1) \
         ORDER BY m.seq DESC, p.ordinal DESC LIMIT 1"
    ))
}

/// What `session_v2` says about one session.
#[derive(Debug, Default, PartialEq)]
pub struct Session {
    pub time_busy: Option<i64>,
    pub time_idle: Option<i64>,
    pub outcome: Option<String>,
    pub cost: f64,
    /// `provider/model`, as opencode's `model` column names them.
    pub model: Option<(String, String)>,
    pub title: Option<String>,
}

impl Session {
    /// A turn runs: it began after the last time the session went idle.
    pub fn running(&self) -> bool {
        self.time_busy
            .is_some_and(|busy| busy > self.time_idle.unwrap_or(-1))
    }

    fn from_row(row: &Map<String, Value>) -> Result<Self> {
        // A column the query asked for is always in the row, null or not; one that is not there is
        // a changed schema, and must not read as "idle".
        let get = |k: &str| {
            row.get(k)
                .with_context(|| format!("opencode's session row has no {k}"))
        };
        let model = get("model")?.as_str().and_then(|m| {
            let m: Value = serde_json::from_str(m).ok()?;
            Some((
                m["providerID"].as_str()?.to_string(),
                m["id"].as_str()?.to_string(),
            ))
        });
        Ok(Self {
            time_busy: millis(get("time_busy")?, "time_busy")?,
            time_idle: millis(get("time_idle")?, "time_idle")?,
            outcome: get("idle_outcome")?.as_str().map(str::to_string),
            cost: get("cost")?.as_f64().unwrap_or(0.0),
            model,
            title: get("title")?
                .as_str()
                .filter(|t| !t.trim().is_empty())
                .map(str::to_string),
        })
    }
}

/// A time column: null while it was never set, else a number. Anything else is a schema this
/// reader does not know, and reading it as null would read a running turn as one that is not.
#[expect(
    clippy::cast_possible_truncation,
    reason = "a time kept as a real is whole milliseconds, far inside i64"
)]
fn millis(value: &Value, column: &str) -> Result<Option<i64>> {
    match value {
        Value::Null => Ok(None),
        Value::Number(n) => n
            .as_i64()
            .or_else(|| n.as_f64().filter(|f| f.is_finite()).map(|f| f as i64))
            .map(Some)
            .with_context(|| format!("opencode's {column} {n} is not a time")),
        other => bail!("opencode's {column} is {other}, not a number"),
    }
}

/// The session's row, `None` while opencode has not written it, which it does with the first
/// message.
pub fn session(data_dir: &Path, id: &str) -> Result<Option<Session>> {
    let rows = query(&data_dir.join("opencode.db"), &session_sql(id)?)?;
    rows.first().map(Session::from_row).transpose()
}

/// The words of the session's last turn, if it had any.
pub fn last_message(data_dir: &Path, id: &str) -> Result<Option<String>> {
    let rows = query(&data_dir.join("opencode.db"), &last_sql(id)?)?;
    Ok(rows
        .first()
        .and_then(|r| r["text"].as_str())
        .filter(|t| !t.trim().is_empty())
        .map(|t| cut(t, LAST_MAX_CHARS)))
}

fn bottom(screen: &str) -> Vec<&str> {
    super::bottom(screen, STATUS_LINES)
}

/// What the screen shows, apart from the database.
struct Screen {
    asks: bool,
    busy: bool,
    prompt: bool,
}

impl Screen {
    fn of(screen: &str) -> Self {
        Self {
            asks: super::prompt_at_bottom(screen, &[PERMISSION_MARK, QUESTION_MARK]).is_some(),
            busy: bottom(screen).iter().any(|l| l.contains(BUSY_MARK)),
            prompt: super::bottom(screen, PROMPT_LINES_FROM_BOTTOM)
                .iter()
                .any(|l| l.contains(IDLE_MARK)),
        }
    }
}

/// The left border of opencode's input box, and of its permission dialogs.
const BORDER: char = '┃';
/// The corner under that border. Only the input box has it: the dialogs that take its place do not.
const CORNER: char = '╹';

/// opencode's input box, whatever text is in it: rows with the border, closed by the corner, near
/// the bottom. A cursor that shows outside those rows is in the text field of something else, such
/// as the command palette.
fn front(look: &Look) -> Front {
    let starts = |row: &str, c: char| row.trim_start().starts_with(c);
    let rows: Vec<&str> = look.screen.lines().collect();
    let Some(corner) = rows.iter().rposition(|row| starts(row, CORNER)) else {
        return Front::NoInputBox;
    };
    let below = rows[corner + 1..].iter().filter(|r| !r.trim().is_empty());
    let first = rows[..corner]
        .iter()
        .rposition(|row| !starts(row, BORDER))
        .map_or(0, |row| row + 1);
    let in_box = (first..corner).contains(&look.y);
    if first < corner && below.count() < PROMPT_LINES_FROM_BOTTOM && (in_box || !look.cursor) {
        Front::InputBox
    } else {
        Front::NoInputBox
    }
}

/// The state from the database row and the screen, and where it came from. The row says a turn
/// runs; the screen says a question is open, and whether this pane is the session at all.
fn state_of(session: Option<&Session>, screen: &Screen) -> (State, Source) {
    // A question comes first: the busy mark stays up while opencode waits on one.
    if screen.asks {
        return (State::Waiting, Source::Screen);
    }
    match session {
        Some(s) if s.running() && screen.busy => (State::Working, Source::Files),
        Some(s) if s.running() => (
            State::Unknown(format!(
                "opencode.db says a turn runs, but {BUSY_MARK:?} is not on screen \
                 (a killed opencode leaves its row running)"
            )),
            Source::Files,
        ),
        Some(_) if screen.busy => (
            State::Unknown(
                "opencode.db says idle, but the screen shows a turn: another session is open \
                 in this pane"
                    .into(),
            ),
            Source::Files,
        ),
        Some(_) => (State::Idle, Source::Files),
        None if screen.busy => (State::Working, Source::Screen),
        None if screen.prompt => (State::Idle, Source::Screen),
        None => (
            State::Unknown(format!(
                "no row for this session in opencode.db yet, and {IDLE_MARK:?} is not on screen"
            )),
            Source::Screen,
        ),
    }
}

/// With no readable row, the questions and the busy mark are all the screen can say. It never
/// proves idle.
fn screen_state(screen: &Screen, why: &str) -> State {
    if screen.asks {
        State::Waiting
    } else if screen.busy {
        State::Working
    } else {
        State::Unknown(format!(
            "cannot read the session from opencode.db ({why}) and no mark on screen says more"
        ))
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
        s.state = State::Unknown("kind.opencode is not in the config".into());
        return s;
    };
    let option = |o: &str| ctx.tmux.session_option(name, o).ok().flatten();
    s.dir = option(DIR_OPTION).map(PathBuf::from);
    s.session_id = option(SESSION_OPTION);
    let asked_model = option(MODEL_OPTION);
    s.model = asked_model.clone();
    s.source = Source::Screen;
    // The database first and the screen last, the freshest look: `assign` presses Enter on what
    // this capture shows.
    let row = s.session_id.clone().map(|id| {
        let row = session(&config.data_dir, &id);
        let last = match &row {
            Ok(Some(_)) => Some(last_message(&config.data_dir, &id)),
            _ => None,
        };
        (row, last)
    });
    let screen = match ctx.tmux.capture(name, 60) {
        Ok(screen) => Screen::of(&screen),
        Err(e) => {
            s.state = State::Unknown(format!("reading the screen: {e:#}"));
            return s;
        }
    };
    let Some((row, last)) = row else {
        s.state = screen_state(&screen, "not started by pitwall: no session id kept");
        return s;
    };
    match row {
        Ok(row) => {
            (s.state, s.source) = state_of(row.as_ref(), &screen);
            if let Some(row) = &row {
                apply_row(row, asked_model.as_deref(), &mut s);
            }
            match last {
                Some(Ok(last)) => s.last = last,
                Some(Err(e)) => {
                    s.note = join_notes(s.note.take(), format!("{e:#}; no last message"));
                }
                None => {}
            }
        }
        Err(e) => {
            s.state = screen_state(&screen, &format!("{e:#}"));
        }
    }
    s
}

/// What the row adds to the agent's: the model it runs, its cost, its title.
fn apply_row(row: &Session, asked: Option<&str>, s: &mut AgentState) {
    if let Some((provider, id)) = &row.model {
        s.model = Some(id.clone());
        // opencode ignores `OPENCODE_MODEL` unless its config reads it, and then runs its own
        // default: the row says which one, so the difference is shown rather than hidden.
        if let Some(asked) = asked
            && asked != format!("{provider}/{id}")
        {
            s.note = join_notes(
                s.note.take(),
                format!(
                    "asked for {asked} but runs {provider}/{id}: opencode's config needs \
                     \"model\": \"{{env:{MODEL_ENV}}}\""
                ),
            );
        }
    }
    // 0 is what opencode records for a local model and for a subscription: not a price.
    if row.cost.is_finite() && row.cost > 0.0 {
        s.cost = Some(Cost {
            usd: row.cost,
            estimate: true,
        });
    }
    if s.on.is_none() {
        s.on.clone_from(&row.title);
    }
    match row.outcome.as_deref() {
        Some(o @ ("failed" | "interrupted")) if !row.running() => {
            s.note = join_notes(s.note.take(), format!("its last turn {o}"));
        }
        _ => {}
    }
}

fn join_notes(note: Option<String>, more: String) -> Option<String> {
    Some(match note {
        Some(note) => format!("{note}; {more}"),
        None => more,
    })
}

/// The command with `{session}` filled in, and what the environment adds: the model, when there
/// is one. The id is `ses_` and letters and digits, so it needs no quoting.
fn launch(config: &OpencodeConfig, model: Option<&str>) -> (String, Vec<(String, String)>, String) {
    let id = new_session_id();
    let command = config.command.replace("{session}", &id);
    let mut env: Vec<(String, String)> = config
        .env
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    if let Some(m) = model {
        env.push((MODEL_ENV.into(), m.into()));
    }
    (command, env, id)
}

/// The model asked for, else the config's, checked.
fn pick_model(config: &OpencodeConfig, asked: Option<&str>) -> Result<Option<String>> {
    let model = asked.or(config.model.as_deref());
    if let Some(m) = model {
        OpencodeConfig::check_model(m)?;
    }
    Ok(model.map(str::to_string))
}

fn keep(ctx: &Ctx, name: &str, dir: &Path, model: Option<&str>, id: &str) -> Result<()> {
    ctx.tmux
        .set_session_option(name, DIR_OPTION, &dir.to_string_lossy())?;
    match model {
        Some(m) => ctx.tmux.set_session_option(name, MODEL_OPTION, m)?,
        None => ctx.tmux.unset_session_option(name, MODEL_OPTION)?,
    }
    ctx.tmux.set_session_option(name, SESSION_OPTION, id)
}

fn start(ctx: &Ctx, name: &str, args: &StartArgs) -> Result<()> {
    let config = kind_config(ctx)?;
    if ctx.tmux.has_session(name)? {
        bail!("{name} already runs");
    }
    if args.effort.is_some() {
        bail!("opencode has no effort setting; --effort is for claude");
    }
    let dir = args.dir.clone().unwrap_or_else(|| config.dir.clone());
    if !dir.is_dir() {
        bail!("{} is not a folder", dir.display());
    }
    let dir = std::path::absolute(&dir).unwrap_or(dir);
    let model = pick_model(config, args.model.as_deref())?;
    let (command, env, id) = launch(config, model.as_deref());
    ctx.tmux.new_session(name, &dir, &env, &command)?;
    // The agent's own status line would repeat inside every pane of a split view.
    ctx.tmux.set_session_option(name, "status", "off")?;
    keep(ctx, name, &dir, model.as_deref(), &id)
}

/// A new conversation is a restart with a new session id. `/new` would work too, but opencode
/// then picks the id itself and pitwall would go on reading the old conversation.
fn clear(ctx: &Ctx, name: &str) -> Result<()> {
    super::require_idle_agent(ctx, name, "not cleared")?;
    restart(ctx, name)
}

/// Ends the process and starts a fresh one, in a new session, with the same name, folder and
/// model.
fn restart(ctx: &Ctx, name: &str) -> Result<()> {
    let config = kind_config(ctx)?;
    super::require_running(ctx, name)?;
    let kept = |o: &str| ctx.tmux.session_option(name, o);
    let dir = kept(DIR_OPTION)?
        .map(PathBuf::from)
        .filter(|d| d.is_absolute() && d.is_dir())
        .unwrap_or_else(|| config.dir.clone());
    let dir = std::path::absolute(&dir).unwrap_or(dir);
    let model = match kept(MODEL_OPTION)? {
        Some(m) => Some(m),
        None => config.model.clone(),
    };
    if let Some(m) = &model {
        OpencodeConfig::check_model(m)?;
    }
    let (command, env, id) = launch(config, model.as_deref());
    // The new id first: a restart cut short after the respawn would leave the old id, whose row
    // says idle, as proof for a process that has not started.
    keep(ctx, name, &dir, model.as_deref(), &id)?;
    ctx.tmux.respawn(name, &dir, &env, &command)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> OpencodeConfig {
        let text = "[kind.opencode]\nprefix = \"O\"\ndir = \"/w\"\n";
        Config::from_toml(text, Path::new("/home/test"))
            .unwrap()
            .kind
            .opencode
            .unwrap()
    }

    fn row(busy: Option<i64>, idle: Option<i64>) -> Session {
        Session {
            time_busy: busy,
            time_idle: idle,
            ..Session::default()
        }
    }

    const RUNNING: Screen = Screen {
        asks: false,
        busy: true,
        prompt: false,
    };
    const ASKING: Screen = Screen {
        asks: true,
        busy: true,
        prompt: false,
    };
    const AT_PROMPT: Screen = Screen {
        asks: false,
        busy: false,
        prompt: false,
    };
    const HOME_SCREEN: Screen = Screen {
        asks: false,
        busy: false,
        prompt: true,
    };

    const PROMPT_AND_BUSY: Screen = Screen {
        asks: false,
        busy: true,
        prompt: true,
    };

    #[test]
    fn the_model_variable_is_pitwalls_to_set() {
        for (key, value) in [("env", "\"x\""), ("secret_env", "[\"echo\", \"x\"]")] {
            let text = format!(
                "[kind.opencode]\nprefix = \"O\"\ndir = \"/w\"\n\
                 {key} = {{ OPENCODE_MODEL = {value} }}\n"
            );
            let e = Config::from_toml(&text, Path::new("/home/test")).unwrap_err();
            let want = format!("kind.opencode.{key} may not set OPENCODE_MODEL");
            assert!(e.to_string().contains(&want), "{e}");
        }
    }

    #[test]
    fn a_turn_runs_when_it_began_after_the_last_idle() {
        assert!(row(Some(5), None).running());
        assert!(row(Some(6), Some(5)).running());
        assert!(!row(Some(5), Some(6)).running());
        assert!(!row(Some(5), Some(5)).running());
        assert!(!row(None, None).running());
        assert!(!row(None, Some(3)).running());
    }

    #[test]
    fn the_row_and_the_screen_give_the_state() {
        let running = row(Some(6), Some(5));
        let done = row(Some(5), Some(6));
        let cases = [
            (Some(&running), &RUNNING, State::Working, Source::Files),
            (Some(&running), &ASKING, State::Waiting, Source::Screen),
            (Some(&done), &AT_PROMPT, State::Idle, Source::Files),
            (Some(&done), &ASKING, State::Waiting, Source::Screen),
            (None, &HOME_SCREEN, State::Idle, Source::Screen),
            (None, &ASKING, State::Waiting, Source::Screen),
            (None, &PROMPT_AND_BUSY, State::Working, Source::Screen),
        ];
        for (session, screen, state, source) in cases {
            assert_eq!(state_of(session, screen), (state, source));
        }
    }

    #[test]
    fn what_cannot_be_proved_is_unknown_never_idle() {
        let running = row(Some(6), Some(5));
        let done = row(Some(5), Some(6));
        let cases = [
            // A killed opencode, or one whose screen scrolled: the row says running for ever.
            (Some(&running), &AT_PROMPT),
            // `/new` typed by hand: another session works in this pane.
            (Some(&done), &RUNNING),
            // No row yet and nothing that says this is opencode's prompt.
            (None, &AT_PROMPT),
        ];
        for (session, screen) in cases {
            let (state, _) = state_of(session, screen);
            assert!(matches!(state, State::Unknown(_)), "{state:?}");
        }
        assert!(matches!(
            screen_state(&AT_PROMPT, "x"),
            State::Unknown(why) if why.contains("opencode.db")
        ));
        assert_eq!(screen_state(&ASKING, "x"), State::Waiting);
        assert_eq!(screen_state(&RUNNING, "x"), State::Working);
        assert!(matches!(screen_state(&HOME_SCREEN, "x"), State::Unknown(_)));
    }

    #[test]
    fn the_screen_is_read_where_each_mark_lives() {
        let filler = "conversation line\n".repeat(super::super::PROMPT_LINES);
        let busy = "  ⬝⬝⬝ esc interrupt        shift+tab agents  ctrl+p commands\n";
        let seen = |screen: &str| {
            let s = Screen::of(screen);
            (s.asks, s.busy, s.prompt)
        };
        assert_eq!(seen(busy), (false, true, false));
        assert_eq!(
            seen("┃  Ask anything… \"Fix broken tests\"\n"),
            (false, false, true)
        );
        assert_eq!(
            seen("Permission required\n  Allow once\n"),
            (true, false, false)
        );
        // The placeholder quoted far above the bottom is not the prompt.
        assert_eq!(
            seen(&format!("Ask anything…\n{filler}")),
            (false, false, false)
        );
        // Text far above the bottom is the conversation quoting a mark.
        assert_eq!(
            seen(&format!("esc interrupt\nPermission required\n{filler}")),
            (false, false, false)
        );
    }

    /// The box as 2.5.1 draws it: a border at its left, and a corner under that.
    #[test]
    fn the_input_box_is_known_by_its_corner_and_the_cursor() {
        let at = |cursor: u8, y: usize, screen: &str| {
            front(&Look::parse(&format!("{cursor} 5 {y} 80 0 0 OC\nopencode\n{screen}")).unwrap())
        };
        let pasted = "  ┃  an older message\n\n  ┃\n  ┃  [Pasted ~3 lines]\n  ┃\n  ┃  Build\n  ╹▀▀▀▀\n   ~/work/acme   ctrl+p commands\n";
        assert_eq!(at(1, 3, pasted), Front::InputBox);
        assert_eq!(at(0, 0, pasted), Front::InputBox, "no cursor shows");
        // In the text field of a palette over it, or in no box at all.
        for y in [0, 1, 7, 500] {
            assert_eq!(at(1, y, pasted), Front::NoInputBox, "{y}");
        }
        // The dialogs that take its place have the border and no corner.
        let reject = "  ┃  △ Reject permission\n  ┃  Tell OpenCode what to do differently\n  ┃\n  ┃  enter confirm  esc cancel\n";
        assert_eq!(at(1, 2, reject), Front::NoInputBox);
        let quoted = format!(
            "{pasted}{}",
            "conversation\n".repeat(PROMPT_LINES_FROM_BOTTOM)
        );
        for screen in ["", "  ╹▀▀▀▀\n", "text\n  ╹▀▀▀▀\n", &quoted, "# ls\n"] {
            assert_eq!(at(0, 0, screen), Front::NoInputBox, "{screen}");
        }
    }

    #[test]
    fn the_command_needs_the_session() {
        let text =
            "[kind.opencode]\nprefix = \"O\"\ndir = \"/w\"\ncommand = \"opencode --standalone\"\n";
        let err = Config::from_toml(text, Path::new("/home/test")).unwrap_err();
        assert!(format!("{err:#}").contains("{session}"), "{err:#}");
    }

    #[test]
    fn the_model_variable_is_not_the_users_to_set() {
        let text = "[kind.opencode]\nprefix = \"O\"\ndir = \"/w\"\n\
                    env = { OPENCODE_MODEL = \"x/y\" }\n";
        let err = Config::from_toml(text, Path::new("/home/test")).unwrap_err();
        assert!(format!("{err:#}").contains("OPENCODE_MODEL"), "{err:#}");
    }

    #[test]
    fn models_are_held_to_model_id_characters() {
        let c = config();
        assert_eq!(
            pick_model(&c, Some("ollama/qwen3:1.7b"))
                .unwrap()
                .as_deref(),
            Some("ollama/qwen3:1.7b")
        );
        assert_eq!(pick_model(&c, None).unwrap(), None);
        for bad in ["", "a b", "x; rm -rf ~", "a\nb", "$(x)"] {
            assert!(pick_model(&c, Some(bad)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn each_start_gets_its_own_session_in_the_command_and_the_environment() {
        let mut c = config();
        c.model = Some("acme/small".into());
        c.env.insert("EXTRA".into(), "1".into());
        let (command, env, id) = launch(&c, c.model.as_deref());
        assert_eq!(command, format!("opencode --standalone --session {id}"));
        assert!(check_session_id(&id).is_ok(), "{id}");
        assert_eq!(id.len(), 30, "ses_ and 26 characters");
        assert_eq!(
            env,
            [
                ("EXTRA".into(), "1".into()),
                (MODEL_ENV.into(), "acme/small".into())
            ]
        );
        let ids: std::collections::HashSet<String> = (0..50).map(|_| new_session_id()).collect();
        assert_eq!(ids.len(), 50, "ids repeat");
        let (_, env, _) = launch(&config(), None);
        assert!(env.is_empty(), "no model, no variable");
    }

    #[test]
    fn an_id_that_is_not_opencodes_never_reaches_a_query() {
        for bad in [
            "",
            "ses_",
            "x' OR '1'='1",
            "ses_a'; DROP TABLE session_v2; --",
            "ses_a b",
            "ses_../../x",
            &format!("ses_{}", "a".repeat(80)),
        ] {
            assert!(session_sql(bad).is_err(), "{bad:?}");
            assert!(last_sql(bad).is_err(), "{bad:?}");
        }
        assert!(session_sql("ses_0123456789abcdefghijklmnop").is_ok());
    }

    #[test]
    fn the_queries_name_their_columns_and_never_touch_the_credential_table() {
        let id = "ses_0123456789abcdefghijklmnop";
        for sql in [session_sql(id).unwrap(), last_sql(id).unwrap()] {
            let lower = sql.to_lowercase();
            // `*` as a column list, in any spelling: `select *`, `select t.*`, `count(*)` aside.
            assert!(!lower.contains("select *"), "{sql}");
            assert!(!lower.contains(".*"), "{sql}");
            for table in ["credential", "account", "env_secret", "control_account"] {
                assert!(!lower.contains(table), "{table} in {sql}");
            }
            assert!(lower.contains(" from session_"), "{sql}");
        }
    }

    #[test]
    fn a_row_with_a_missing_column_is_an_error_not_an_idle() {
        let full: Map<String, Value> = serde_json::from_str(
            r#"{"time_busy": 6, "time_idle": 5, "idle_outcome": null, "cost": 0.5,
                "model": "{\"id\":\"small\",\"providerID\":\"acme\"}", "title": "Fix it"}"#,
        )
        .unwrap();
        let s = Session::from_row(&full).unwrap();
        assert!(s.running());
        assert_eq!(s.model, Some(("acme".into(), "small".into())));
        assert_eq!(s.title.as_deref(), Some("Fix it"));
        for column in [
            "time_busy",
            "time_idle",
            "idle_outcome",
            "cost",
            "model",
            "title",
        ] {
            let mut cut = full.clone();
            cut.remove(column);
            let err = Session::from_row(&cut).unwrap_err().to_string();
            assert!(err.contains(column), "{err}");
        }
    }

    #[test]
    fn a_time_that_is_not_a_whole_number_is_never_read_as_unset() {
        let row = |busy: &str, idle: &str| -> Result<Session> {
            let json = format!(
                r#"{{"time_busy": {busy}, "time_idle": {idle}, "idle_outcome": null,
                    "cost": 0, "model": null, "title": null}}"#
            );
            Session::from_row(&serde_json::from_str(&json)?)
        };
        // A real kept as a real, and nothing at all: both are times or unset.
        assert!(row("3000.0", "2000.0").unwrap().running());
        assert!(row("3000", "null").unwrap().running());
        assert!(!row("null", "null").unwrap().running());
        // Text, a flag or a nested value is a schema this reader does not know.
        for odd in [
            "\"3000\"",
            "\"2026-12-01T10:00:00Z\"",
            "true",
            "[3000]",
            "{}",
        ] {
            let err = row(odd, "2000").unwrap_err().to_string();
            assert!(err.contains("time_busy"), "{odd}: {err}");
            assert!(row("3000", odd).is_err(), "{odd}");
        }
    }

    #[test]
    fn opencodes_own_question_waits() {
        let screen = "Which one?\n  1. staging\n  Type your own answer\n";
        assert!(Screen::of(screen).asks);
        assert_eq!(
            state_of(Some(&row(Some(6), Some(5))), &Screen::of(screen)).0,
            State::Waiting
        );
        let config = config_with_opencode();
        let marks = (KIND.prompt_marks)(&config);
        assert!(marks.contains(&QUESTION_MARK) && marks.contains(&PERMISSION_MARK));
    }

    fn config_with_opencode() -> Config {
        let text = "[kind.opencode]\nprefix = \"O\"\ndir = \"/w\"\n";
        Config::from_toml(text, Path::new("/home/test")).unwrap()
    }

    #[test]
    fn a_model_that_is_not_the_one_asked_for_is_said() {
        let mut s = AgentState::stopped("O1", "opencode");
        let row = Session {
            model: Some(("acme".into(), "default".into())),
            ..Session::default()
        };
        apply_row(&row, Some("acme/small"), &mut s);
        assert_eq!(s.model.as_deref(), Some("default"));
        assert!(
            s.note.as_deref().unwrap().contains("acme/small"),
            "{:?}",
            s.note
        );
        let mut same = AgentState::stopped("O1", "opencode");
        apply_row(&row, Some("acme/default"), &mut same);
        assert_eq!(same.note, None);
    }

    #[test]
    fn zero_cost_is_not_a_price() {
        let mut s = AgentState::stopped("O1", "opencode");
        apply_row(&Session::default(), None, &mut s);
        assert_eq!(s.cost, None);
        let priced = Session {
            cost: 0.0123,
            ..Session::default()
        };
        apply_row(&priced, None, &mut s);
        assert_eq!(
            s.cost,
            Some(Cost {
                usd: 0.0123,
                estimate: true
            })
        );
    }
}
