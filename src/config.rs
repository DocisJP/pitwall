use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::app::{self, APP};
use crate::github::repo::Repo;
use crate::kinds::codex::CodexConfig;
use crate::kinds::generic::GenericConfig;
use crate::kinds::opencode::OpencodeConfig;
use crate::kinds::transcript::{Price, default_prices};
use crate::kinds::{self, KINDS};
use crate::launch::{self, SecretEnv};
use crate::palette::{Selection, ThemeName};

/// Everything `pitwall` needs to find the agents. A key is never in it: `secret_env` holds the
/// command that prints one. `env` values are not hidden from other processes.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default, skip_serializing_if = "TmuxConfig::is_unset")]
    pub tmux: TmuxConfig,
    pub kind: KindsConfig,
    /// Agents with a name and a command of their own: `[agent.Manager]`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub agent: BTreeMap<String, NamedAgent>,
    #[serde(default)]
    pub theme: ThemeConfig,
    /// GitHub features; a workspace without the section has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub github: Option<GithubConfig>,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct ThemeConfig {
    /// A built-in theme.
    pub name: String,
    /// Slot name to `#rrggbb`, on top of the theme's colours.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub colors: BTreeMap<String, String>,
}

impl Default for ThemeConfig {
    fn default() -> Self {
        Self {
            name: ThemeName::NeonRain.as_str().into(),
            colors: BTreeMap::new(),
        }
    }
}

impl ThemeConfig {
    /// The theme in effect. `no_color` forces `mono`, after the config has been checked.
    pub fn selection(&self, no_color: bool) -> Result<Selection> {
        let configured = Selection::new(&self.name, &self.colors)?;
        Ok(if no_color {
            Selection::MONO
        } else {
            configured
        })
    }
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TmuxConfig {
    /// A legacy override of the workspace's derived socket, kept only so live agents stay
    /// reachable during a migration. A value with a `/` is a socket path (`tmux -S`), anything
    /// else a socket name (`tmux -L`). The file may leave it out but never set it to `""`: no
    /// workspace drives the user's own default server.
    #[serde(
        default,
        deserialize_with = "non_empty_socket",
        skip_serializing_if = "Option::is_none"
    )]
    pub socket: Option<String>,
}

impl TmuxConfig {
    /// The override, if the file sets one.
    pub fn socket_override(&self) -> Option<&str> {
        self.socket.as_deref()
    }

    fn is_unset(&self) -> bool {
        self.socket.is_none()
    }
}

fn non_empty_socket<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    let socket = String::deserialize(d)?;
    if socket.is_empty() {
        return Err(serde::de::Error::custom(
            "socket = \"\" (the default tmux server) is not allowed: \
             remove the line to use the workspace's own socket",
        ));
    }
    Ok(Some(socket))
}

/// One table per kind. A kind left out of the file is not offered.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct KindsConfig {
    pub claude: Option<ClaudeConfig>,
    pub antigravity: Option<AntigravityConfig>,
    pub codex: Option<CodexConfig>,
    /// One named table per tool: `[kind.generic.aider]`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub generic: BTreeMap<String, GenericConfig>,
    pub opencode: Option<OpencodeConfig>,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ClaudeConfig {
    pub prefix: String,
    /// Where an engineer starts unless `--dir` says otherwise.
    pub dir: PathBuf,
    /// Passed to every engineer explicitly: a running tmux server builds a new session's
    /// environment from its own, not from the shell that asked for it.
    pub config_dir: PathBuf,
    /// `{name}` is replaced by the agent's name, `{model}` and `{effort}`, when present, by
    /// `--model`/`--effort`, else `model`/`effort`.
    pub command: String,
    /// The default for `{model}`, a Claude Code model id or alias.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// The default for `{effort}`, one of `EFFORTS`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// What the pane shows while a turn runs. Only the screen fallback uses it.
    pub busy_mark: String,
    /// Extra environment for every engineer, for example `ANTHROPIC_BASE_URL` for a local model.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// Keys, each as the command that prints it: see `crate::launch`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub secret_env: SecretEnv,
    /// Dollars per million tokens by model id, for the cost estimate. Left out, the built-in
    /// list prices are used; given, it replaces them whole.
    #[serde(default = "default_prices")]
    pub prices: BTreeMap<String, Price>,
}

/// One agent that is not a prefix and a number. All it leaves out comes from its kind's table.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NamedAgent {
    /// Only `claude`.
    pub kind: String,
    /// Left out, the kind's `dir`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dir: Option<PathBuf>,
    /// Takes the kind's placeholders. `{name}` is optional: one agent runs it, so nothing is
    /// lost when it gives the session another name.
    pub command: String,
}

impl NamedAgent {
    const NAME_MAX: usize = 32;

    fn validate(&self, name: &str, config: &Config) -> Result<()> {
        // The name goes into a tmux target and a shell command. The capital keeps it apart from
        // the tmux sessions pitwall makes for itself.
        let ok = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
        if !name.starts_with(|c: char| c.is_ascii_uppercase())
            || !name.chars().all(ok)
            || name.len() > Self::NAME_MAX
        {
            bail!(
                "agent name {name:?} must be a capital letter, then letters, digits, - or _, {} \
                 at most",
                Self::NAME_MAX
            );
        }
        if let Some(kind) = kinds::numbered_table(config, name) {
            bail!("agent name {name:?} reads as a prefix and a number of kind {kind}");
        }
        if self.kind != kinds::claude::KIND.name {
            bail!(
                "agent.{name}.kind is {:?}, but only \"claude\" agents can have a name of their own",
                self.kind
            );
        }
        if config.kind.claude.is_none() {
            bail!("agent.{name} needs a [kind.claude] table, which the config does not have");
        }
        if self.command.trim().is_empty() {
            bail!("agent.{name}.command is empty");
        }
        Ok(())
    }
}

/// The values `{effort}` takes.
pub const EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max"];

impl ClaudeConfig {
    /// The model goes into a shell command, so it is held to the characters model ids and
    /// aliases use (`claude-opus-5-5`, `opus[1m]`).
    pub fn check_model(model: &str) -> Result<()> {
        let safe = |c: char| c.is_ascii_alphanumeric() || "-._:/[]".contains(c);
        if model.is_empty() || !model.chars().all(safe) {
            bail!("model {model:?} may hold only letters, digits and - . _ : / [ ]");
        }
        Ok(())
    }

    pub fn check_effort(effort: &str) -> Result<()> {
        if !EFFORTS.contains(&effort) {
            bail!("effort {effort:?} is not one of {}", EFFORTS.join(", "));
        }
        Ok(())
    }

    pub(crate) fn validate(&self) -> Result<()> {
        if !self.command.contains("{name}") {
            bail!(
                "kind.claude.command must contain {{name}}, got {:?}",
                self.command
            );
        }
        // A default the command never uses would be shown and kept as if it ran.
        for (key, value) in [("model", &self.model), ("effort", &self.effort)] {
            if value.is_some() && !self.command.contains(&format!("{{{key}}}")) {
                bail!(
                    "kind.claude.{key} is set but kind.claude.command has no {{{key}}}, got {:?}",
                    self.command
                );
            }
        }
        if let Some(m) = &self.model {
            Self::check_model(m).context("kind.claude.model")?;
        }
        if let Some(e) = &self.effort {
            Self::check_effort(e).context("kind.claude.effort")?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AntigravityConfig {
    pub prefix: String,
    /// Where an agent starts unless `--dir` says otherwise.
    pub dir: PathBuf,
    /// `{model}` is replaced by `--model`, else `model`.
    #[serde(default = "default_antigravity_command")]
    pub command: String,
    /// An id from `agy models`.
    #[serde(default = "default_antigravity_model")]
    pub model: String,
    /// What the bottom of the pane shows while a turn runs.
    #[serde(default = "default_antigravity_busy_mark")]
    pub busy_mark: String,
    /// What the pane shows while a command waits for approval.
    #[serde(default = "default_antigravity_approval_mark")]
    pub approval_mark: String,
    /// The CLI's own folder, which holds `conversation_summaries.db` and `conversations/`.
    #[serde(default = "default_antigravity_data_dir")]
    pub data_dir: PathBuf,
    /// Passes the start folder's `.agents/settings.json` to agy with `--settings`. Off unless
    /// chosen: the file comes with the repository, so its author would set the agent's settings.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub repo_settings: bool,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// Keys, each as the command that prints it: see `crate::launch`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub secret_env: SecretEnv,
}

/// `accept-edits` still asks before every shell command; `auto` asks only before the unsafe ones.
fn default_antigravity_command() -> String {
    "agy --mode auto --model {model}".into()
}

fn default_antigravity_model() -> String {
    "gemini-4-neon-high".into()
}

/// agy 1.5.25 shows `esc to cancel` at the bottom left while busy and `? for shortcuts` idle.
fn default_antigravity_busy_mark() -> String {
    "esc to cancel".into()
}

fn default_antigravity_approval_mark() -> String {
    "Run this command?".into()
}

/// The desktop app keeps its own conversations in `~/.gemini/antigravity`; `agy` uses this one.
fn default_antigravity_data_dir() -> PathBuf {
    PathBuf::from("~/.gemini/antigravity-cli")
}

impl Config {
    /// The setup used when there is no config file: one claude kind that starts in `$HOME`,
    /// with Claude Code's own `~/.claude` as its config dir. Other kinds are opt-in through the
    /// config file. `claude_config_dir` is `$CLAUDE_CONFIG_DIR` when set.
    pub fn builtin(home: &Path, claude_config_dir: Option<PathBuf>) -> Self {
        Self {
            tmux: TmuxConfig::default(),
            kind: KindsConfig {
                claude: Some(ClaudeConfig {
                    prefix: "E".into(),
                    dir: home.to_path_buf(),
                    config_dir: claude_config_dir.unwrap_or_else(|| home.join(".claude")),
                    command: "claude -n {name}".into(),
                    model: None,
                    effort: None,
                    busy_mark: "esc to interrupt".into(),
                    env: BTreeMap::new(),
                    secret_env: SecretEnv::new(),
                    prices: default_prices(),
                }),
                ..KindsConfig::default()
            },
            agent: BTreeMap::new(),
            theme: ThemeConfig::default(),
            github: None,
        }
    }

    pub fn from_toml(text: &str, home: &Path) -> Result<Self> {
        let mut config: Self = parse_toml(text)?;
        config.expand_home(home);
        config.validate()?;
        launch::validate(&mut config)?;
        Ok(config)
    }

    /// What `workspace new` writes when not given `--from`: the built-in setup as TOML, with
    /// `~` and `$CLAUDE_CONFIG_DIR` resolved into absolute paths, so the file never depends on
    /// the environment of whoever reads it later.
    pub fn template(home: &Path) -> Result<String> {
        let builtin = toml::to_string_pretty(&Self::builtin(home, claude_config_dir_env()))?;
        Ok(KINDS.iter().fold(builtin, |text, k| text + k.template))
    }

    /// Reads one config file. Unlike [`Config::load`] a missing file is an error: a workspace
    /// always has its file, so its absence is never a reason to fall back to the built-in.
    pub fn load_from(path: &Path) -> Result<Self> {
        let home = home_dir()?;
        let text = fs::read_to_string(path)
            .with_context(|| format!("reading the config {}", path.display()))?;
        Self::from_toml(&text, &home)
            .with_context(|| format!("reading the config {}", path.display()))
    }

    /// Reads the config file if there is one, else the built-in setup. A file that exists but
    /// does not parse is an error, never a silent fall back to the defaults. Returns the path
    /// and whether the file existed.
    pub fn load() -> Result<(Self, PathBuf, bool)> {
        let home = home_dir()?;
        let path = config_path(&home);
        // A path that cannot even be checked goes on to `load_from`, which reports why.
        if !path.try_exists().unwrap_or(true) {
            return Ok((Self::builtin(&home, claude_config_dir_env()), path, false));
        }
        Ok((Self::load_from(&path)?, path, true))
    }

    fn expand_home(&mut self, home: &Path) {
        for kind in KINDS {
            for folder in (kind.folders)(self) {
                *folder = expand(folder, home);
            }
        }
        for dir in self.agent.values_mut().filter_map(|a| a.dir.as_mut()) {
            *dir = expand(dir, home);
        }
        if let Some(g) = &mut self.github {
            g.expand_home(home);
        }
    }

    fn validate(&self) -> Result<()> {
        self.theme.selection(false)?;
        let prefixes: Vec<&str> = KINDS
            .iter()
            .flat_map(|k| (k.tables)(self))
            .map(|t| t.prefix)
            .collect();
        for (i, p) in prefixes.iter().enumerate() {
            if p.is_empty() || !p.chars().all(|c| c.is_ascii_uppercase()) {
                bail!("kind prefix {p:?} must be one or more capital letters");
            }
            // A name is a prefix and a number, so one prefix may not start another.
            if prefixes[i + 1..]
                .iter()
                .any(|q| q.starts_with(p) || p.starts_with(q))
            {
                bail!("kind prefixes {prefixes:?} overlap, so a name could belong to two kinds");
            }
        }
        for kind in KINDS {
            (kind.validate)(self)?;
        }
        for (name, agent) in &self.agent {
            agent.validate(name, self)?;
        }
        if let Some(g) = &self.github {
            g.validate()?;
        }
        Ok(())
    }
}

/// `[github]`: where the workspace's repository is checked out and how to reach GitHub.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GithubConfig {
    /// The main checkout; agents' worktrees are added from it.
    pub clone: PathBuf,
    /// `[HOST/]OWNER/NAME`. Left out, it comes from the remote; given, it must match it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<Repo>,
    /// The remote fetched from and pushed to.
    #[serde(default = "default_remote")]
    pub remote: String,
    /// Left out, the repository's default branch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    /// Left out, `<clone>-wt`: see [`GithubConfig::worktrees_dir`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktrees: Option<PathBuf>,
    /// A file appended to every brief as the workspace's rules.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rules: Option<PathBuf>,
    /// The gh binary: a name looked up on `PATH`, or a path.
    #[serde(default = "default_gh")]
    pub gh: PathBuf,
}

fn default_remote() -> String {
    "origin".into()
}

fn default_gh() -> PathBuf {
    PathBuf::from("gh")
}

impl GithubConfig {
    /// Only `clone` set, everything else at its default.
    pub fn new(clone: PathBuf) -> Self {
        Self {
            clone,
            repo: None,
            remote: default_remote(),
            base: None,
            worktrees: None,
            rules: None,
            gh: default_gh(),
        }
    }

    /// `worktrees`, else `<clone>-wt` beside the clone.
    pub fn worktrees_dir(&self) -> PathBuf {
        if let Some(w) = &self.worktrees {
            return w.clone();
        }
        let mut name = self.clone.file_name().unwrap_or_default().to_os_string();
        name.push("-wt");
        self.clone.with_file_name(name)
    }

    fn expand_home(&mut self, home: &Path) {
        self.clone = expand(&self.clone, home);
        self.gh = expand(&self.gh, home);
        for p in [&mut self.worktrees, &mut self.rules].into_iter().flatten() {
            *p = expand(p, home);
        }
    }

    // `remote` and `base` end up as git arguments: one starting with `-` would read as a flag.
    fn validate(&self) -> Result<()> {
        if self.clone.as_os_str().is_empty() || self.clone.file_name().is_none() {
            bail!("github.clone {:?} is not a folder", self.clone);
        }
        let ok = |c: char| c.is_ascii_alphanumeric() || "-_./".contains(c);
        if self.remote.is_empty() || self.remote.starts_with('-') || !self.remote.chars().all(ok) {
            bail!("github.remote {:?} is not a remote name", self.remote);
        }
        if let Some(b) = &self.base
            && (b.is_empty()
                || b.starts_with('-')
                || b.chars().any(|c| c.is_whitespace() || c.is_control()))
        {
            bail!("github.base {b:?} is not a branch name");
        }
        if self.gh.as_os_str().is_empty() {
            bail!("github.gh is empty: remove the line to use gh from PATH");
        }
        Ok(())
    }
}

/// Only the `[tmux] socket` override of a config file, for listing workspaces without parsing
/// (and failing on) every kind in every file. The file must still be valid TOML.
pub(crate) fn read_socket_override(path: &Path) -> Result<Option<String>> {
    #[derive(Deserialize)]
    struct TmuxOnly {
        #[serde(default)]
        tmux: TmuxConfig,
    }
    let text =
        fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))?;
    let head: TmuxOnly =
        parse_toml(&text).with_context(|| format!("cannot parse {}", path.display()))?;
    Ok(head.tmux.socket_override().map(str::to_owned))
}

/// Parses config text. A failure names the line and the column, never the source line or a
/// value: a value under `env` may be a secret. The `toml` error is not kept as the source, since
/// its `Display` quotes the line. No key either: finding it means parsing TOML by hand, one more
/// parser that could take a piece of a value for a key.
pub fn parse_toml<T: DeserializeOwned>(text: &str) -> Result<T> {
    toml::from_str(text).map_err(|e| anyhow!(redacted(&e, text)))
}

fn redacted(e: &toml::de::Error, text: &str) -> String {
    // Answered here: a field kept in `GithubConfig` to refuse it would be listed among the
    // expected keys of every other typo.
    let message = if e.message().starts_with("unknown field `trusted_bots`") {
        "github.trusted_bots was removed: bots are never trusted, delete the line".to_owned()
    } else {
        without_value(e.message())
    };
    let Some(before) = e.span().and_then(|s| text.get(..s.start)) else {
        return message;
    };
    let line_start = before.rfind('\n').map_or(0, |i| i + 1);
    let line = before.matches('\n').count() + 1;
    let column = before[line_start..].chars().count() + 1;
    format!("line {line}, column {column}: {message}")
}

/// serde puts the value it got into some messages (`invalid type: string "abc", expected a
/// map`): keep what was expected, drop what was found.
fn without_value(message: &str) -> String {
    for kind in ["invalid type", "invalid value", "unknown variant"] {
        if message.starts_with(kind) {
            return match message.rfind(", expected ") {
                Some(i) => format!("{kind}{}", &message[i..]),
                None => kind.to_owned(),
            };
        }
    }
    message.to_owned()
}

fn claude_config_dir_env() -> Option<PathBuf> {
    env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
}

pub fn home_dir() -> Result<PathBuf> {
    env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
        .context("HOME is not set")
}

/// `PITWALL_CONFIG`, else `$XDG_CONFIG_HOME/pitwall/config.toml`, else
/// `~/.config/pitwall/config.toml`.
pub fn config_path(home: &Path) -> PathBuf {
    if let Some(p) = env::var_os(app::env("CONFIG")) {
        return PathBuf::from(p);
    }
    xdg("XDG_CONFIG_HOME", home, ".config")
        .join(APP)
        .join("config.toml")
}

/// `PITWALL_STATE_DIR`, else `$XDG_STATE_HOME/pitwall`, else `~/.local/state/pitwall`. `pitwall`'s
/// own files only. Absolute, like every path [`xdg`] gives.
pub fn state_dir(home: &Path) -> PathBuf {
    match env::var_os(app::env("STATE_DIR")) {
        Some(p) => absolute(PathBuf::from(p)),
        None => xdg("XDG_STATE_HOME", home, ".local/state").join(APP),
    }
}

/// `$<var>` when set and not empty, else `home/<fallback>`, made absolute.
pub(crate) fn xdg(var: &str, home: &Path, fallback: &str) -> PathBuf {
    xdg_from(env::var_os(var), home, fallback)
}

fn xdg_from(value: Option<std::ffi::OsString>, home: &Path, fallback: &str) -> PathBuf {
    absolute(
        value
            .filter(|v| !v.is_empty())
            .map_or_else(|| home.join(fallback), PathBuf::from),
    )
}

/// `path` against the folder this process started in, once, so a state or config path never
/// means another file after a `cd`, a child's own folder or git's `-C`. `std::path::absolute`
/// fails only on an empty path or an unreadable current folder; then the path stays as it is,
/// and the first command that reads the current folder reports it.
fn absolute(path: PathBuf) -> PathBuf {
    std::path::absolute(&path).unwrap_or(path)
}

fn expand(path: &Path, home: &Path) -> PathBuf {
    match path.strip_prefix("~") {
        Ok(rest) => home.join(rest),
        Err(_) => path.to_path_buf(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOME: &str = "/home/test";

    fn full() -> String {
        r#"
[tmux]
socket = "pitwall-test"

[kind.claude]
prefix = "E"
dir = "~/work"
config_dir = "~/.claude-x"
command = "claude -n {name}"
busy_mark = "esc to interrupt"
env = { ANTHROPIC_BASE_URL = "http://localhost:8080" }

[kind.antigravity]
prefix = "G"
dir = "~/work"
"#
        .into()
    }

    #[test]
    fn parses_and_expands_home() {
        let c = Config::from_toml(&full(), Path::new(HOME)).unwrap();
        assert_eq!(c.tmux.socket.as_deref(), Some("pitwall-test"));
        let claude = c.kind.claude.unwrap();
        assert_eq!(claude.dir, PathBuf::from("/home/test/work"));
        assert_eq!(claude.config_dir, PathBuf::from("/home/test/.claude-x"));
        assert_eq!(claude.env["ANTHROPIC_BASE_URL"], "http://localhost:8080");
        let g = c.kind.antigravity.unwrap();
        assert_eq!(g.dir, PathBuf::from("/home/test/work"));
        assert_eq!(
            g.data_dir,
            PathBuf::from("/home/test/.gemini/antigravity-cli")
        );
        assert_eq!(g.command, "agy --mode auto --model {model}");
        assert_eq!(g.model, "gemini-4-neon-high");
        assert_eq!(g.busy_mark, "esc to cancel");
        assert!(!g.repo_settings, "a repository's settings are opt-in");
    }

    #[test]
    fn a_kind_can_be_left_out() {
        let text = full()
            .split("[kind.antigravity]")
            .next()
            .unwrap()
            .to_string();
        let c = Config::from_toml(&text, Path::new(HOME)).unwrap();
        assert!(c.kind.antigravity.is_none());
    }

    fn with_agent(name: &str, keys: &str) -> Result<Config> {
        let text = format!("{}\n[agent.{name}]\n{keys}\n", full());
        Config::from_toml(&text, Path::new(HOME))
    }

    #[test]
    fn a_named_agent_round_trips_with_its_home_expanded() {
        let keys = "kind = \"claude\"\ndir = \"~/lead\"\ncommand = \"claude --resume x\"";
        let c = with_agent("Manager", keys).unwrap();
        assert_eq!(
            c.agent["Manager"].dir,
            Some(PathBuf::from("/home/test/lead"))
        );
        let again = toml::to_string_pretty(&c).unwrap();
        assert_eq!(Config::from_toml(&again, Path::new(HOME)).unwrap(), c);
    }

    #[test]
    fn a_named_agent_that_cannot_work_is_refused() {
        let good = "kind = \"claude\"\ncommand = \"claude\"";
        let long = "M".repeat(NamedAgent::NAME_MAX + 1);
        let cases = [
            ("E9", good, "of kind claude"),
            ("G12", good, "of kind antigravity"),
            ("manager", good, "capital letter"),
            ("\"Man ager\"", good, "capital letter"),
            ("\"M.x\"", good, "capital letter"),
            (&long, good, "capital letter"),
            (
                "Manager",
                "kind = \"antigravity\"\ncommand = \"agy\"",
                "only \"claude\"",
            ),
            (
                "Manager",
                "kind = \"claude\"\ncommand = \" \"",
                "command is empty",
            ),
        ];
        for (name, keys, want) in cases {
            let e = with_agent(name, keys).unwrap_err().to_string();
            assert!(e.contains(want), "{name}: {e}");
        }
        let text = format!("[kind]\n[agent.Manager]\n{good}\n");
        let e = Config::from_toml(&text, Path::new(HOME))
            .unwrap_err()
            .to_string();
        assert!(e.contains("needs a [kind.claude] table"), "{e}");
    }

    #[test]
    fn unknown_keys_are_errors() {
        let text = full().replace("busy_mark", "busy_mrak");
        let err = Config::from_toml(&text, Path::new(HOME)).unwrap_err();
        assert!(format!("{err:#}").contains("busy_mrak"), "{err:#}");
    }

    #[test]
    fn a_theme_is_checked_and_no_color_wins() {
        let text = full() + "[theme]\nname = \"sodium\"\n[theme.colors]\naccent = \"#00f0ff\"\n";
        let c = Config::from_toml(&text, Path::new(HOME)).unwrap();
        assert_eq!(c.theme.selection(false).unwrap().name, ThemeName::Sodium);
        assert_eq!(c.theme.selection(true).unwrap(), Selection::MONO);
        let err = Config::from_toml(&text.replace("#00f0ff", "cyan"), Path::new(HOME)).unwrap_err();
        assert!(err.to_string().contains("\"cyan\""), "{err}");
    }

    #[test]
    fn overlapping_prefixes_are_errors() {
        let text = full().replace("prefix = \"G\"", "prefix = \"EG\"");
        let err = Config::from_toml(&text, Path::new(HOME)).unwrap_err();
        assert!(err.to_string().contains("overlap"), "{err}");
    }

    #[test]
    fn prefix_must_be_capitals() {
        let text = full().replace("prefix = \"G\"", "prefix = \"g\"");
        assert!(Config::from_toml(&text, Path::new(HOME)).is_err());
    }

    #[test]
    fn command_needs_the_name() {
        let text = full().replace("claude -n {name}", "claude");
        let err = Config::from_toml(&text, Path::new(HOME)).unwrap_err();
        assert!(err.to_string().contains("{name}"), "{err}");
    }

    #[test]
    fn claude_model_and_effort_are_read() {
        let text = full().replace(
            "command = \"claude -n {name}\"",
            "command = \"claude -n {name} --model {model} --effort {effort}\"\nmodel = \"opus\"\neffort = \"xhigh\"",
        );
        let c = Config::from_toml(&text, Path::new(HOME)).unwrap();
        let claude = c.kind.claude.unwrap();
        assert_eq!(claude.model.as_deref(), Some("opus"));
        assert_eq!(claude.effort.as_deref(), Some("xhigh"));
    }

    #[test]
    fn an_unknown_effort_is_an_error_naming_it() {
        let text = full().replace(
            "command = \"claude -n {name}\"",
            "command = \"claude -n {name} --effort {effort}\"\neffort = \"extreme\"",
        );
        let err = Config::from_toml(&text, Path::new(HOME)).unwrap_err();
        assert!(format!("{err:#}").contains("\"extreme\""), "{err:#}");
    }

    #[test]
    fn a_claude_default_needs_its_placeholder() {
        let text = full().replace(
            "command = \"claude -n {name}\"",
            "command = \"claude -n {name}\"\nmodel = \"opus\"",
        );
        let err = Config::from_toml(&text, Path::new(HOME)).unwrap_err();
        assert!(err.to_string().contains("no {model}"), "{err}");
    }

    #[test]
    fn antigravity_command_needs_the_model() {
        let text = full() + "command = \"agy\"\n";
        let err = Config::from_toml(&text, Path::new(HOME)).unwrap_err();
        assert!(err.to_string().contains("{model}"), "{err}");
    }

    #[test]
    fn builtin_takes_the_claude_config_dir() {
        let c = Config::builtin(Path::new(HOME), Some("/x/claude".into()));
        assert_eq!(
            c.kind.claude.unwrap().config_dir,
            PathBuf::from("/x/claude")
        );
        let c = Config::builtin(Path::new(HOME), None);
        assert_eq!(
            c.kind.claude.unwrap().config_dir,
            PathBuf::from("/home/test/.claude")
        );
    }

    #[test]
    fn builtin_has_only_the_claude_kind() {
        let c = Config::builtin(Path::new(HOME), None);
        assert_eq!(c.kind.claude.unwrap().dir, PathBuf::from(HOME));
        assert!(c.kind.antigravity.is_none());
    }

    #[test]
    fn socket_is_optional_but_never_empty() {
        let c = Config::from_toml(&full(), Path::new(HOME)).unwrap();
        assert_eq!(c.tmux.socket_override(), Some("pitwall-test"));

        let text = full().replace("[tmux]\nsocket = \"pitwall-test\"\n", "");
        let c = Config::from_toml(&text, Path::new(HOME)).unwrap();
        assert_eq!(c.tmux.socket_override(), None);

        let err =
            Config::from_toml(&full().replace("pitwall-test", ""), Path::new(HOME)).unwrap_err();
        assert!(format!("{err:#}").contains("not allowed"), "{err:#}");
    }

    #[test]
    fn an_unset_socket_is_not_written() {
        let text = toml::to_string_pretty(&Config::builtin(Path::new(HOME), None)).unwrap();
        assert!(!text.contains("tmux") && !text.contains("socket"), "{text}");
    }

    #[test]
    fn template_is_the_builtin_with_absolute_paths() {
        let home = Path::new(HOME);
        let text = Config::template(home).unwrap();
        assert!(!text.contains('~'), "{text}");
        assert!(text.contains("\n# repo_settings = false\n"), "{text}");
        assert_eq!(
            Config::from_toml(&text, home).unwrap(),
            Config::builtin(home, claude_config_dir_env())
        );
    }

    #[test]
    fn load_from_reads_one_file_and_needs_it() {
        let t = tempfile::tempdir().unwrap();
        let path = t.path().join("acme.toml");
        let e = format!("{:#}", Config::load_from(&path).unwrap_err());
        assert!(e.contains(&path.display().to_string()), "{e}");

        fs::write(&path, full().replace('~', "/home/x")).unwrap();
        let c = Config::load_from(&path).unwrap();
        assert_eq!(c.kind.claude.unwrap().dir, PathBuf::from("/home/x/work"));

        fs::write(&path, full().replace("busy_mark", "busy_mrak")).unwrap();
        let e = format!("{:#}", Config::load_from(&path).unwrap_err());
        assert!(e.contains(&path.display().to_string()), "{e}");
    }

    #[test]
    fn socket_override_is_read_without_the_kinds() {
        let t = tempfile::tempdir().unwrap();
        let path = t.path().join("a.toml");
        fs::write(&path, full()).unwrap();
        assert_eq!(
            read_socket_override(&path).unwrap().as_deref(),
            Some("pitwall-test")
        );
        // Kinds are not checked here: `load_from` does that for the workspace in use.
        fs::write(&path, "[kind.claude]\nprefix = \"e\"\n").unwrap();
        assert_eq!(read_socket_override(&path).unwrap(), None);
        for bad in [
            "[tmux]\nsocket = \"\"\n",
            "[tmux]\nsokcet = \"x\"\n",
            "not toml",
        ] {
            fs::write(&path, bad).unwrap();
            let e = format!("{:#}", read_socket_override(&path).unwrap_err());
            assert!(e.contains(&path.display().to_string()), "{bad}: {e}");
        }
    }

    #[test]
    fn github_is_optional_and_off_by_default() {
        assert!(
            Config::from_toml(&full(), Path::new(HOME))
                .unwrap()
                .github
                .is_none()
        );
        let text = toml::to_string_pretty(&Config::builtin(Path::new(HOME), None)).unwrap();
        assert!(!text.contains("github"), "{text}");
    }

    #[test]
    fn github_defaults_and_home() {
        let text = full() + "[github]\nclone = \"~/work/acme\"\n";
        let g = Config::from_toml(&text, Path::new(HOME))
            .unwrap()
            .github
            .unwrap();
        assert_eq!(g, GithubConfig::new("/home/test/work/acme".into()));
        assert_eq!(g.remote, "origin");
        assert_eq!(g.gh, PathBuf::from("gh"));
        assert_eq!(g.worktrees_dir(), PathBuf::from("/home/test/work/acme-wt"));
    }

    #[test]
    fn github_reads_every_key() {
        let text = full()
            + r#"
[github]
clone = "~/work/acme"
repo = "ghe.acme.test/acme/widgets"
remote = "upstream"
base = "develop"
worktrees = "~/work/acme-lanes"
rules = "~/work/acme/LANES.md"
gh = "~/bin/gh"
"#;
        let g = Config::from_toml(&text, Path::new(HOME))
            .unwrap()
            .github
            .unwrap();
        assert_eq!(
            g.repo.as_ref().unwrap().to_string(),
            "ghe.acme.test/acme/widgets"
        );
        assert_eq!(g.remote, "upstream");
        assert_eq!(g.base.as_deref(), Some("develop"));
        assert_eq!(
            g.worktrees_dir(),
            PathBuf::from("/home/test/work/acme-lanes")
        );
        assert_eq!(
            g.rules,
            Some(PathBuf::from("/home/test/work/acme/LANES.md"))
        );
        assert_eq!(g.gh, PathBuf::from("/home/test/bin/gh"));
    }

    #[test]
    fn github_round_trips_through_toml() {
        let text = full() + "[github]\nclone = \"/home/x/acme\"\nrepo = \"acme/widgets\"\n";
        let c = Config::from_toml(&text, Path::new(HOME)).unwrap();
        let again = toml::to_string_pretty(&c).unwrap();
        assert!(
            again.contains("repo = \"github.com/acme/widgets\""),
            "{again}"
        );
        assert_eq!(Config::from_toml(&again, Path::new(HOME)).unwrap(), c);
    }

    #[test]
    fn github_bad_values_are_errors_naming_them() {
        for (line, named) in [
            ("repo = \"widgets\"", "\"widgets\""),
            ("repo = \"acme/../x\"", "acme/../x"),
            ("remote = \"--upload-pack=x\"", "--upload-pack=x"),
            ("remote = \"\"", "github.remote"),
            ("base = \"-x\"", "\"-x\""),
            ("gh = \"\"", "github.gh"),
            ("tokne = \"x\"", "tokne"),
        ] {
            let text = format!("{}[github]\nclone = \"/home/x/acme\"\n{line}\n", full());
            let e = format!(
                "{:#}",
                Config::from_toml(&text, Path::new(HOME)).unwrap_err()
            );
            assert!(e.contains(named), "{line}: {e}");
        }
        let text = full() + "[github]\nrepo = \"acme/widgets\"\n";
        let e = format!(
            "{:#}",
            Config::from_toml(&text, Path::new(HOME)).unwrap_err()
        );
        assert!(e.contains("clone"), "{e}");
    }

    #[test]
    fn github_trusted_bots_is_refused_as_removed() {
        for value in ["[\"dependabot[bot]\"]", "[]"] {
            let text = format!(
                "{}[github]\nclone = \"/home/x/acme\"\ntrusted_bots = {value}\n",
                full()
            );
            let e = format!(
                "{:#}",
                Config::from_toml(&text, Path::new(HOME)).unwrap_err()
            );
            assert!(
                e.contains("github.trusted_bots was removed: bots are never trusted"),
                "{e}"
            );
            assert!(!e.contains("dependabot"), "{e}");
        }
        let text = full() + "[github]\nclone = \"/home/x/acme\"\ntokne = 1\n";
        let e = format!(
            "{:#}",
            Config::from_toml(&text, Path::new(HOME)).unwrap_err()
        );
        assert!(!e.contains("trusted_bots"), "{e}");
    }

    #[test]
    fn builtin_round_trips_through_toml() {
        let home = Path::new(HOME);
        let builtin = Config::builtin(home, None);
        let text = toml::to_string_pretty(&builtin).unwrap();
        assert_eq!(Config::from_toml(&text, home).unwrap(), builtin);
    }

    /// What `main` prints for a config that does not parse.
    fn printed_error(text: &str) -> String {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, text).unwrap();
        let e = Config::load_from(&path).unwrap_err();
        crate::display::display_safe(&format!("{e:?}"), true)
    }

    const CLAUDE: &str = "[kind.claude]\nprefix = \"E\"\ndir = \"~/w\"\n";

    #[test]
    fn a_config_error_never_prints_an_env_value() {
        let cases = [
            // Unterminated string in an env table.
            (format!("{CLAUDE}\n[kind.claude.env]\nSECRET_TOKEN = \"abc123\n"), "line 6, column 23:"),
            // Wrong type in an env table.
            (format!("{CLAUDE}\n[kind.claude.env]\nSECRET_TOKEN = 123456\n"), "line 6, column 16:"),
            // Inline env table.
            (format!("{CLAUDE}env = {{ A = \"ok\", SECRET_TOKEN = [\"abc123\"] }}\n"), "line 4, column 34:"),
            // serde quotes a string it did not expect.
            (format!("{CLAUDE}env = \"abc123\"\n"), "line 4, column 7: invalid type, expected a map"),
            // Any kind's env, and an unterminated literal string with an escape in it.
            ("[kind.antigravity]\nprefix = \"G\"\n\n[kind.antigravity.env]\nSECRET_TOKEN = '\x1b]abc123\n".to_owned(), "line 5, column 25:"),
        ];
        for (text, want) in cases {
            let e = printed_error(&text);
            assert!(e.contains(want), "{e}");
            assert!(e.contains("config.toml"), "the file is named: {e}");
            for leak in ["abc123", "123456", "SECRET_TOKEN", "key "] {
                assert!(!e.contains(leak), "{leak} leaked: {e}");
            }
        }
    }

    #[test]
    fn text_inside_a_string_never_reaches_the_error() {
        let env = format!("{CLAUDE}\n[kind.claude.env]\n");
        let cases = [
            // A control character, where the error starts, right after a `=` inside the value.
            (
                format!("{env}SECRET_TOKEN = \"hunter2=\x01\""),
                "line 6, column 25:",
            ),
            (
                format!("{CLAUDE}env = {{ A = 'x, hunter2=\x01' }}"),
                "line 4, column 25:",
            ),
            // Lines inside a multi-line string, whose start looks like a key.
            (
                format!("{env}SECRET_TOKEN = \"\"\"\nhunter2=x\\q\n\"\"\"\n"),
                "line 7, column 11: ",
            ),
            (
                format!("{env}SECRET_TOKEN = '''\nok'''\nX = \"\"\"\nhunter2=\\q\"\"\"\n"),
                "line 9, column 10: ",
            ),
            (
                format!("{env}SECRET_TOKEN = \"\"\"\nhunter2=\x01\"\"\"\n"),
                "line 7, column 9: ",
            ),
        ];
        for (text, want) in cases {
            let e = printed_error(&text);
            for leak in ["hunter2", "SECRET_TOKEN", "key "] {
                assert!(e.contains(want) && !e.contains(leak), "{leak} leaked: {e}");
            }
        }
    }

    #[test]
    fn unknown_variants_drop_the_value_but_keep_what_was_expected() {
        assert_eq!(
            without_value("unknown variant `abc123`, expected `a` or `b`"),
            "unknown variant, expected `a` or `b`"
        );
        assert_eq!(
            without_value("invalid value: string \", expected \\\"x\", expected a theme"),
            "invalid value, expected a theme"
        );
        assert_eq!(without_value("invalid type: map"), "invalid type");
        assert_eq!(
            without_value("missing field `prefix`"),
            "missing field `prefix`"
        );
    }

    #[test]
    fn the_socket_reader_does_not_print_env_values_either() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(
            &path,
            format!("{CLAUDE}\n[kind.claude.env]\nSECRET_TOKEN = \"abc123\n"),
        )
        .unwrap();
        let e = format!("{:?}", read_socket_override(&path).unwrap_err());
        assert!(e.contains("line 6") && !e.contains("abc123"), "{e}");
    }

    #[test]
    fn state_and_config_homes_are_absolute() {
        let cwd = std::env::current_dir().unwrap();
        let rel = Path::new("rel-home");
        assert_eq!(
            xdg_from(None, rel, ".local/state"),
            cwd.join("rel-home/.local/state")
        );
        assert_eq!(
            xdg_from(Some("rel-state".into()), rel, ".local/state"),
            cwd.join("rel-state")
        );
        assert_eq!(
            xdg_from(Some("".into()), Path::new("/home/x"), ".config"),
            Path::new("/home/x/.config")
        );
        // Whatever the environment sets, the result never depends on a later `cd`.
        assert!(state_dir(rel).is_absolute());
    }
}
