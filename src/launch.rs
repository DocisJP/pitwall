//! `pitwall launch`, which runs in an agent's pane in place of its command: it gets the keys the
//! kind's `secret_env` names, sets them in its own process only and becomes the command
//! (`docs/design/kinds.md` section 5). So a key is in no argument, no tmux environment and none of
//! pitwall's other processes.

use std::collections::BTreeMap;
use std::env;
use std::fmt;
use std::io::{self, BufRead, BufReader, PipeReader, PipeWriter, Read, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{self, Child, Command, ExitStatus, Stdio};
use std::str::FromStr;
use std::sync::LazyLock;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, bail, ensure};

use crate::app;
use crate::config::Config;
use crate::kinds::{self, KINDS, Members};
use crate::tmux::Tmux;
use crate::workspace::TAG;

/// A `secret_env` table: a variable's name to the command, as an argument vector, that prints its
/// value.
pub type SecretEnv = BTreeMap<String, Vec<String>>;

/// The session option that is set from before the launcher starts until it becomes the agent. An
/// idle mark of the old agent until the respawn, or in what a key command prints after it, would
/// pass for the new agent's, so there is no moment without it. A dead pane's counts for nothing. Its value is the
/// start's [`Mark`].
pub(crate) const LAUNCHING: &str = app::option!("launching");

/// One start of one agent, so a launcher ends only its own: a second restart sets a new mark while
/// the first one's launcher may still run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mark(String);

impl Mark {
    fn new() -> Result<Self> {
        let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH)?;
        Ok(Self(format!("{}-{}", process::id(), now.as_nanos())))
    }
}

/// Checked, since it goes into a tmux format and a tmux command line.
impl FromStr for Mark {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        ensure!(
            !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit() || b == b'-'),
            "a mark holds only digits and -"
        );
        Ok(Self(s.to_owned()))
    }
}

impl fmt::Display for Mark {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Found once, at the start: on Linux a binary that was replaced since has no usable path.
static EXE: LazyLock<Option<PathBuf>> = LazyLock::new(|| env::current_exe().ok());

/// Long enough to unlock a password manager.
const TIME_LIMIT: Duration = Duration::from_secs(60);
const POLL: Duration = Duration::from_millis(10);
const VALUE_MAX: usize = 8 << 10;

/// What one config table says about its agents' environment.
struct Table {
    name: String,
    members: Members,
    env: Vec<String>,
    secret_env: SecretEnv,
}

/// Every kind's tables. `&mut` only because that is what the `Kind` row's functions take.
fn tables(config: &mut Config) -> Vec<Table> {
    let of_kind = |kind: &kinds::Kind| {
        let named: Vec<(String, Members)> = (kind.tables)(config)
            .into_iter()
            .map(|t| (t.name.clone(), Members::of(config, &t)))
            .collect();
        let envs: Vec<Vec<String>> = (kind.envs)(config)
            .into_iter()
            .map(|e| e.keys().cloned().collect())
            .collect();
        let secrets = (kind.secret_envs)(config).into_iter().map(|s| s.clone());
        named
            .into_iter()
            .zip(envs)
            .zip(secrets)
            .map(|(((name, members), env), secret_env)| Table {
                name,
                members,
                env,
                secret_env,
            })
            .collect::<Vec<_>>()
    };
    KINDS.iter().flat_map(of_kind).collect()
}

/// Checks every `secret_env`. An error names the variable, never an argument of its command.
pub(crate) fn validate(config: &mut Config) -> Result<()> {
    for table in tables(config) {
        for (name, command) in &table.secret_env {
            let key = format!("kind.{}.secret_env.{name}", table.name);
            check_name(name).with_context(|| key.clone())?;
            ensure!(
                !table.env.contains(name),
                "{key} is also in kind.{}.env: keep one",
                table.name
            );
            ensure!(
                command.first().is_some_and(|p| !p.trim().is_empty()),
                "{key} must be a program and its arguments, such as [\"pass\", \"show\", \"acme\"]"
            );
        }
    }
    Ok(())
}

/// The variables `gh` takes a token from.
const GITHUB_TOKENS: [&str; 4] = [
    "GH_TOKEN",
    "GITHUB_TOKEN",
    "GH_ENTERPRISE_TOKEN",
    "GITHUB_ENTERPRISE_TOKEN",
];

fn check_name(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty()
            && !name.starts_with(|c: char| c.is_ascii_digit())
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'),
        "a variable's name may hold only letters, digits and _, and not start with a digit"
    );
    let ours = app::env("");
    ensure!(
        name != "PATH" && !["LD_", "DYLD_", &ours].iter().any(|p| name.starts_with(p)),
        "this variable chooses what runs, so it cannot come from secret_env"
    );
    ensure!(
        !GITHUB_TOKENS.contains(&name),
        "`gh` takes a GitHub token from this variable, so it cannot come from secret_env"
    );
    Ok(())
}

/// Puts the launcher in front of the commands of the agents whose table has a `secret_env`.
#[derive(Debug, Clone)]
pub struct Launcher {
    exe: Option<PathBuf>,
    /// The file the config was read from. Not the workspace's name: the agent's `env` may change
    /// `XDG_CONFIG_HOME` or `HOME`, where the launcher would look for it.
    config_file: Option<PathBuf>,
    /// The agents of each table with a `secret_env`.
    with_keys: Vec<Members>,
}

impl Launcher {
    pub(crate) fn new(config: &mut Config, config_file: Option<&Path>) -> Self {
        Self {
            exe: EXE.clone(),
            config_file: config_file.map(Path::to_owned),
            with_keys: tables(config)
                .into_iter()
                .filter(|t| !t.secret_env.is_empty())
                .map(|t| t.members)
                .collect(),
        }
    }

    /// What tmux runs for `agent`, and the mark to set before it does: the launcher's argument
    /// vector, which holds no key and which tmux runs with no shell. `None` when the agent has no
    /// `secret_env`.
    pub(crate) fn argv(&self, agent: &str, command: &str) -> Result<Option<(Vec<String>, Mark)>> {
        if !self.with_keys.iter().any(|m| m.has(agent)) {
            return Ok(None);
        }
        // Never started without its key: it could fall back to a login and bill someone else.
        let exe = self
            .exe
            .as_deref()
            .with_context(|| format!("finding the {} binary, for secret_env", app::APP))?;
        let config_file = self
            .config_file
            .as_deref()
            .context("secret_env needs the config's file")?;
        // The pane's folder is the agent's.
        let config_file = std::path::absolute(config_file)?;
        let mark = Mark::new()?;
        let argv = [
            &exe.to_string_lossy(),
            "launch",
            agent,
            "--config",
            &config_file.to_string_lossy(),
            "--mark",
            &mark.0,
            "--",
            command,
        ];
        Ok(Some((argv.map(str::to_owned).to_vec(), mark)))
    }
}

/// Becomes `command`, run by the shell tmux would have used, with the agent's keys in its
/// environment. Returns only on failure, and then the agent does not run.
pub fn run(config_file: &Path, agent: &str, mark: &Mark, command: &str) -> Result<()> {
    // The pane's folder is the agent's, which may hold a file of that name.
    ensure!(
        config_file.is_absolute(),
        "{agent} was not started: --config must be an absolute path"
    );
    let mut config = Config::load_from(config_file)?;
    kinds::require_kind(&config, agent)?;
    let secret_env = tables(&mut config)
        .into_iter()
        .find(|t| t.members.has(agent))
        .map(|t| t.secret_env)
        .filter(|s| !s.is_empty())
        // It had one when this was started: the file has changed, or was read half written.
        .with_context(|| format!("{agent} was not started: the config has no secret_env for it"))?;
    // Before any key command: from another pane, this would act on an agent it is not.
    let pane = OwnPane::find(agent)?;
    pane.check_workspace(config_file)?;
    pane.enter(mark)?;
    let mut keys = Vec::new();
    for (name, source) in &secret_env {
        let value = read_key(source, TIME_LIMIT)
            .with_context(|| name.clone())
            .with_context(|| format!("{agent} was not started: it has no key"))?;
        keys.push((name, value));
    }
    pane.leave(mark)?;
    let shell = env::var_os("SHELL")
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "/bin/sh".into());
    let failed = Command::new(&shell)
        .arg("-c")
        .arg(command)
        .envs(keys)
        .exec();
    Err(failed).with_context(|| format!("running {}", shell.display()))
}

/// The agent's pane, which this process was started in. What it does there, tmux does only while
/// this process is still the pane's, judged in the same step: a restart may replace it any time.
struct OwnPane {
    tmux: Tmux,
    agent: String,
    /// The pane by its id, in the agent's session.
    target: String,
    /// A tmux format, true while the pane's process is this one.
    is_ours: String,
}

impl OwnPane {
    fn find(agent: &str) -> Result<Self> {
        let refused = || {
            format!(
                "`{} launch` runs only as the process of {agent}'s own tmux pane",
                app::APP
            )
        };
        let id = env::var("TMUX_PANE").unwrap_or_default();
        ensure!(
            id.strip_prefix('%')
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())),
            refused()
        );
        let tmux = own_server().with_context(refused)?;
        let pid = process::id();
        // Listed, not asked for by its id: tmux takes a pane of another session in a target that
        // names this one.
        let session = format!("={agent}");
        let panes = tmux
            .run(&[
                "list-panes",
                "-s",
                "-t",
                &session,
                "-F",
                "#{pane_id} #{pane_pid}",
            ])
            .with_context(refused)?;
        ensure!(panes.lines().any(|p| p == format!("{id} {pid}")), refused());
        Ok(Self {
            tmux,
            agent: agent.to_owned(),
            target: format!("={agent}:.{id}"),
            is_ours: format!("#{{==:#{{pane_pid}},{pid}}}"),
        })
    }

    /// Refuses a server tagged as another workspace's, whose agent of the same name would get this
    /// one's keys. The first start on a server tags it only afterwards, so no tag passes, as in
    /// `workspace::check_server`.
    fn check_workspace(&self, config_file: &Path) -> Result<()> {
        // A config is named after its workspace.
        let ours = config_file.file_stem().unwrap_or_default();
        if let Some(tag) = self.tmux.global_option(TAG)? {
            ensure!(
                ours == tag.as_str(),
                "{} was not started: its tmux server belongs to workspace {tag}, not {}",
                self.agent,
                ours.display()
            );
        }
        Ok(())
    }

    /// Marks the pane as launching. A start did so already, but a respawn done by hand did not.
    /// A mark that is there stays (`-o`): it may be that of a restart about to replace this.
    fn enter(&self, mark: &Mark) -> Result<()> {
        let set = format!("set-option -oq -t {} {LAUNCHING} {mark}", self.target);
        self.only_if(&self.is_ours, &set)
    }

    /// Empties the pane and its title, since what the last agent and the key commands left there is
    /// not this agent's, and drops the mark. `-T` selects no pane.
    fn leave(&self, mark: &Mark) -> Result<()> {
        let t = &self.target;
        self.only_if(
            &format!("#{{&&:{},#{{==:#{{{LAUNCHING}}},{mark}}}}}", self.is_ours),
            &format!(
                "send-keys -R -t {t} ; clear-history -t {t} ; select-pane -t {t} -T '' ; \
                 set-option -u -t {t} {LAUNCHING}"
            ),
        )
    }

    /// `commands` is a tmux command line: it holds only fixed text, the target and a mark.
    fn only_if(&self, condition: &str, commands: &str) -> Result<()> {
        let commands = format!("{commands} ; display-message -p done");
        let args = ["if-shell", "-F", "-t", &self.target, condition, &commands];
        ensure!(
            self.tmux.run(&args)?.trim_end() == "done",
            "{} was not started here: another start is replacing this one",
            self.agent
        );
        Ok(())
    }
}

/// The server this pane is on, by the path in `$TMUX`: the pane's environment is the server's, so
/// it may derive another path from the workspace's name.
fn own_server() -> Result<Tmux> {
    let tmux = env::var("TMUX").unwrap_or_default();
    match tmux.rsplitn(3, ',').last() {
        Some(socket) if socket.contains('/') => Tmux::new(socket),
        _ => bail!("$TMUX names no tmux server"),
    }
}

/// The one place a key comes from: the first line `command` prints. An error names the program
/// and how it ended, never its arguments or anything it printed. stdin and the terminal stay
/// connected, and the command stays in the terminal's foreground group, so it can ask for a
/// password; stderr is dropped, since it could hold the key and pane text is read and stored.
fn read_key(command: &[String], limit: Duration) -> Result<String> {
    let (program, args) = command.split_first().context("no command")?;
    let deadline = Instant::now() + limit;
    let (reader, writer) = io::pipe().context("making a pipe")?;
    let theirs = writer.try_clone().context("making a pipe")?;
    let mut child = Command::new(program)
        .args(args)
        .stdout(theirs)
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("running {program}"))?;
    let (line, status) = match finish(&mut child, reader, writer, deadline) {
        Ok(ended) => ended,
        Err(e) => {
            stop(&mut child);
            return Err(e.context(format!("{program} was stopped")));
        }
    };
    ensure!(
        status.success(),
        "{program} failed ({status}). What it printed is not shown: run it yourself to see why"
    );
    value_of(line).with_context(|| format!("what {program} printed cannot be used"))
}

/// Waits for the command's first line and its end. A failure is an end by itself: a process the
/// command left behind may hold the pipe open, and then the line never comes. After a good end,
/// `writer`, this process's own end of the pipe, ends a line that has no newline: all that the
/// command printed is in the pipe before it, so the line is whole and nothing waits for the pipe to
/// close.
fn finish(
    child: &mut Child,
    reader: PipeReader,
    writer: PipeWriter,
    deadline: Instant,
) -> Result<(Vec<u8>, ExitStatus)> {
    let lines = first_line(reader);
    let mut writer = Some(writer);
    let mut line = None;
    loop {
        let status = child.try_wait().context("waiting for it")?;
        if let Some(failed) = status.filter(|s| !s.success()) {
            return Ok((Vec::new(), failed));
        }
        if status.is_some()
            && let Some(mut writer) = writer.take()
        {
            writer.write_all(b"\n").context("ending its output")?;
        }
        if line.is_none() {
            line = match lines.recv_timeout(POLL) {
                Ok(read) => Some(checked_line(read.context("reading its output")?)?),
                Err(RecvTimeoutError::Timeout) => None,
                Err(e @ RecvTimeoutError::Disconnected) => {
                    return Err(e).context("reading its output");
                }
            };
        } else {
            thread::sleep(POLL);
        }
        if let Some(status) = status
            && let Some(line) = line.take()
        {
            return Ok((line, status));
        }
        ensure!(Instant::now() < deadline, "it did not finish in time");
    }
}

/// At most `VALUE_MAX` bytes and a line end. What follows is read and dropped, so a command that
/// prints more does not fail on a closed pipe. The thread is never joined: a process the command
/// left behind could hold the pipe open.
fn first_line(out: PipeReader) -> Receiver<io::Result<Vec<u8>>> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut out = BufReader::new(out);
        let mut line = Vec::new();
        let read = out
            .by_ref()
            .take(VALUE_MAX as u64 + 2)
            .read_until(b'\n', &mut line);
        if tx.send(read.map(|_| line)).is_ok() {
            io::copy(&mut out, &mut io::sink())
        } else {
            Ok(0)
        }
    });
    rx
}

fn checked_line(mut line: Vec<u8>) -> Result<Vec<u8>> {
    if line.pop_if(|b| *b == b'\n').is_some() {
        line.pop_if(|b| *b == b'\r');
    }
    ensure!(
        line.len() <= VALUE_MAX,
        "its first line is over {VALUE_MAX} bytes"
    );
    Ok(line)
}

/// Only the command itself: what it started shares the launcher's process group, which gets a
/// hangup when the launcher, the pane's first process, exits.
fn stop(child: &mut Child) {
    #[expect(
        clippy::let_underscore_must_use,
        reason = "best-effort: the child may have exited already"
    )]
    let _ = child.kill();
    #[expect(
        clippy::let_underscore_must_use,
        reason = "best-effort: reaping a child that was just killed"
    )]
    let _ = child.wait();
}

#[expect(
    clippy::map_err_ignore,
    reason = "the error would carry the bytes, which may be the key"
)]
fn value_of(line: Vec<u8>) -> Result<String> {
    let value =
        String::from_utf8(line).map_err(|_| anyhow::anyhow!("its first line is not UTF-8"))?;
    ensure!(!value.trim().is_empty(), "its first line is empty");
    ensure!(
        !value.chars().any(char::is_control),
        "its first line holds a control character"
    );
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    const DUMMY: &str = "dummy-value-0000";

    fn sh(script: &str) -> Vec<String> {
        ["sh", "-c", script].map(String::from).to_vec()
    }

    fn read(script: &str) -> Result<String> {
        read_key(&sh(script), Duration::from_secs(20))
    }

    #[test]
    fn the_key_is_the_first_line() {
        let longest = "k".repeat(VALUE_MAX);
        let cases = [
            (format!("printf {DUMMY}"), DUMMY),
            (format!("echo {DUMMY}"), DUMMY),
            (format!("printf '{DUMMY}\\r\\n'"), DUMMY),
            (format!("echo {DUMMY}; echo user: x"), DUMMY),
            // The rest is read, so the command does not die on a closed pipe.
            (
                format!("echo {DUMMY}; head -c 1000000 /dev/zero && exit 0"),
                DUMMY,
            ),
            (format!("echo {DUMMY}; echo noise >&2"), DUMMY),
            (format!("echo {longest}"), longest.as_str()),
        ];
        for (script, want) in cases {
            assert_eq!(read(&script).unwrap(), want, "{script:.80}");
        }
    }

    #[test]
    fn an_unusable_key_is_an_error_that_shows_nothing_printed() {
        let cases = [
            ("exit 0".to_owned(), "is empty"),
            (format!("echo; echo {DUMMY}"), "is empty"),
            (format!("printf '{DUMMY}\\033[2J'"), "control character"),
            (format!("printf '{DUMMY}\\tx'"), "control character"),
            (format!("printf '{DUMMY}\\377'"), "not UTF-8"),
            (
                format!("echo {DUMMY}; echo {DUMMY} >&2; exit 3"),
                "exit status: 3",
            ),
            (format!("printf {DUMMY}; kill -9 $$"), "signal: 9"),
            (
                format!("yes {DUMMY} | tr -d '\\n' | head -c 1000000"),
                "over 8192 bytes",
            ),
        ];
        for (script, want) in cases {
            let e = format!("{:?}", read(&script).unwrap_err());
            assert!(e.contains(want), "{script}: {e}");
            assert!(e.contains("sh"), "names the program: {e}");
            assert!(!e.contains("dummy"), "{script}: {e}");
        }
        let missing = ["/nowhere/key-tool".to_owned(), DUMMY.to_owned()];
        let e = format!("{:?}", read_key(&missing, TIME_LIMIT).unwrap_err());
        assert!(e.contains("/nowhere/key-tool") && !e.contains(DUMMY), "{e}");
    }

    /// Whether the process whose id a script wrote to `pid_file` runs.
    fn is_running(pid_file: &Path) -> bool {
        let pid = std::fs::read_to_string(pid_file).unwrap();
        let out = Command::new("kill")
            .args(["-0", pid.trim()])
            .output()
            .unwrap();
        out.status.success()
    }

    #[test]
    fn a_failure_is_reported_although_a_child_holds_the_pipe() {
        let dir = tempfile::tempdir().unwrap();
        let pid = dir.path().join("pid");
        for line in ["", "printf dummy; ", "echo dummy; "] {
            let script = format!("{line}sleep 30 & echo $! > '{}'; exit 3", pid.display());
            let start = Instant::now();
            let e = format!("{:?}", read(&script).unwrap_err());
            assert!(e.contains("exit status: 3"), "{e}");
            assert!(!e.contains("dummy"), "{e}");
            assert!(start.elapsed() < Duration::from_secs(10), "{line:?}");
            assert!(is_running(&pid), "the child had to hold the pipe");
            let left = std::fs::read_to_string(&pid).unwrap();
            Command::new("kill").arg(left.trim()).status().unwrap();
        }
    }

    #[test]
    fn a_key_is_whole_and_at_once_although_a_child_holds_the_pipe() {
        let dir = tempfile::tempdir().unwrap();
        let pid = dir.path().join("pid");
        let longest = "k".repeat(VALUE_MAX);
        for print in [
            format!("printf {DUMMY}"),
            format!("echo {DUMMY}"),
            format!("printf {longest}"),
        ] {
            let script = format!("{print}; sleep 30 & echo $! > '{}'", pid.display());
            let start = Instant::now();
            let key = read(&script).unwrap();
            assert!(print.ends_with(&format!(" {key}")), "{print:.80}");
            assert!(start.elapsed() < Duration::from_secs(10), "{print:.80}");
            assert!(is_running(&pid), "the child had to hold the pipe");
            let left = std::fs::read_to_string(&pid).unwrap();
            Command::new("kill").arg(left.trim()).status().unwrap();
        }
    }

    #[test]
    fn a_relative_config_is_refused_before_it_is_read() {
        let mark = Mark::new().unwrap();
        for path in ["acme.toml", "./acme.toml", "../acme.toml", ""] {
            let e = run(Path::new(path), "R1", &mark, "repl").unwrap_err();
            assert!(e.to_string().contains("absolute path"), "{path:?}: {e}");
        }
    }

    #[test]
    fn a_mark_cannot_carry_a_tmux_command() {
        let mark = Mark::new().unwrap();
        assert_eq!(mark.to_string().parse::<Mark>().unwrap(), mark);
        for bad in ["", "1 ; kill-server", "#{pid}", "1}", "1,1", "'", "a"] {
            assert!(bad.parse::<Mark>().is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_command_that_hangs_is_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let pid = dir.path().join("pid");
        let wrote = format!("echo $$ > '{}'", pid.display());
        // Before the first line, after it, and with the pipe closed.
        for script in [
            format!("{wrote}; printf {DUMMY}; exec sleep 30"),
            format!("{wrote}; echo {DUMMY}; exec sleep 30"),
            format!("{wrote}; echo {DUMMY}; exec sleep 30 >&-"),
        ] {
            let start = Instant::now();
            let e = read_key(&sh(&script), Duration::from_secs(1)).unwrap_err();
            let e = format!("{e:?}");
            assert!(e.contains("did not finish in time"), "{e}");
            assert!(!e.contains("dummy"), "{e}");
            assert!(start.elapsed() < Duration::from_secs(10));
            assert!(!is_running(&pid), "{script}");
        }
    }

    fn config(rest: &str) -> Result<Config> {
        let text = format!(
            "[kind.generic.repl]\nprefix = \"R\"\ndir = \"/w\"\ncommand = \"repl\"\n{rest}\n\
             [kind.antigravity]\nprefix = \"G\"\ndir = \"/w\"\n"
        );
        Config::from_toml(&text, Path::new("/home/x"))
    }

    #[test]
    fn a_bad_table_is_refused_without_showing_an_argument() {
        let cases = [
            (
                "env = { A_KEY = \"1\" }\nsecret_env = { A_KEY = [\"echo\", \"dummy\"] }",
                "also in kind.generic.repl.env",
            ),
            (
                "secret_env = { PATH = [\"echo\", \"dummy\"] }",
                "chooses what runs",
            ),
            (
                "secret_env = { LD_PRELOAD = [\"echo\", \"dummy\"] }",
                "chooses what runs",
            ),
            (
                "secret_env = { DYLD_INSERT_LIBRARIES = [\"echo\", \"dummy\"] }",
                "chooses what runs",
            ),
            (
                "secret_env = { PITWALL_TMUX = [\"echo\", \"dummy\"] }",
                "chooses what runs",
            ),
            (
                "secret_env = { \"A=B\" = [\"echo\", \"dummy\"] }",
                "only letters",
            ),
            ("secret_env = { \"\" = [\"echo\"] }", "only letters"),
            ("secret_env = { \"1A\" = [\"echo\"] }", "start with a digit"),
            ("secret_env = { A_KEY = [] }", "a program and its arguments"),
            (
                "secret_env = { A_KEY = [\" \"] }",
                "a program and its arguments",
            ),
            // A key written where its command goes, and a shell string.
            ("secret_env = { A_KEY = \"dummy\" }", "expected a sequence"),
        ];
        for (rest, want) in cases {
            let e = format!("{:?}", config(rest).unwrap_err());
            assert!(e.contains(want), "{rest}: {e}");
            assert!(!e.contains("dummy"), "{rest}: {e}");
        }
    }

    #[test]
    fn no_github_token_is_passed_on() {
        for name in GITHUB_TOKENS {
            let rest = format!("secret_env = {{ {name} = [\"echo\", \"dummy\"] }}");
            let e = format!("{:?}", config(&rest).unwrap_err());
            assert!(e.contains(name), "{e}");
            assert!(e.contains("takes a GitHub token"), "{e}");
        }
        config("secret_env = { GITLAB_TOKEN = [\"echo\", \"dummy\"] }").unwrap();
    }

    #[test]
    fn only_agents_with_a_secret_env_get_the_launcher() {
        let mut with = config("secret_env = { A_KEY = [\"echo\", \"dummy\"] }").unwrap();
        let mut launcher = Launcher::new(&mut with, Some(Path::new("/home/x/acme.toml")));
        launcher.exe = Some("/opt/pitwall".into());
        let (argv, mark) = launcher.argv("R1", "repl 'x y'; $(id)").unwrap().unwrap();
        assert_eq!(
            argv,
            [
                "/opt/pitwall",
                "launch",
                "R1",
                "--config",
                "/home/x/acme.toml",
                "--mark",
                &mark.to_string(),
                "--",
                "repl 'x y'; $(id)"
            ]
        );
        assert_eq!(launcher.argv("G1", "agy").unwrap(), None);
        launcher.config_file = None;
        assert!(launcher.argv("R1", "repl").is_err(), "never without a key");
        let without = Launcher::new(&mut config("").unwrap(), None);
        assert_eq!(without.argv("R1", "repl").unwrap(), None);
    }

    /// Started without the launcher it would run with no key, and could bill another login.
    #[test]
    fn a_named_agent_gets_its_kinds_launcher() {
        let text = "[kind.claude]\nprefix = \"E\"\ndir = \"/w\"\nconfig_dir = \"/c\"\n\
                    command = \"claude -n {name}\"\nbusy_mark = \"esc\"\n\
                    secret_env = { A_KEY = [\"echo\", \"dummy\"] }\n\
                    [agent.Manager]\nkind = \"claude\"\ncommand = \"claude\"\n";
        let mut config = Config::from_toml(text, Path::new("/home/x")).unwrap();
        let mut launcher = Launcher::new(&mut config, Some(Path::new("/home/x/acme.toml")));
        launcher.exe = Some("/opt/pitwall".into());
        assert!(launcher.argv("Manager", "claude").unwrap().is_some());
        assert!(launcher.argv("Other", "claude").unwrap().is_none());
    }
}
