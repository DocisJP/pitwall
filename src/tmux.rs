use std::env;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::app;
use crate::launch::{LAUNCHING, Launcher, Mark};

/// Where Homebrew puts tmux on Apple silicon and on Intel Macs. A shell started outside a login
/// profile may not have them on PATH.
const FALLBACK_DIRS: &[&str] = &["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin"];

/// Waits between the attempts of a command that failed only because tmux could not open a
/// pseudo-terminal: three retries, 350 ms at most.
const PTY_RETRY_DELAYS: [Duration; 3] = [
    Duration::from_millis(50),
    Duration::from_millis(100),
    Duration::from_millis(200),
];

/// How long one tmux command may take. tmux answers in milliseconds; the slowest is the first start
/// of a server, which reads the user's `tmux.conf` and may run its plugins, on a busy machine. So
/// only a server that hangs reaches this: on macOS one spun in `forkpty` for over three minutes.
const TIME_LIMIT: Duration = Duration::from_secs(10);
const EXIT_POLL: Duration = Duration::from_millis(1);

/// A tmux command that exited with an error.
#[derive(Debug)]
struct Failed {
    args: String,
    stderr: String,
}

impl std::fmt::Display for Failed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "tmux {} failed: {}", self.args, self.stderr)
    }
}

impl std::error::Error for Failed {}

/// A tmux command that was given up on.
#[derive(Debug)]
struct TimedOut {
    /// The commands' names only: an argument may be a value of the config's `env`.
    commands: String,
    limit: Duration,
}

impl std::fmt::Display for TimedOut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "tmux {} did not finish in {} s and was stopped; the tmux server may hang, and may \
             still do it later. Look for a tmux process at 100% CPU (`top`). If it stays there, \
             end it with `kill -9 <PID>`, which ends every agent on that server, and start them \
             again",
            self.commands,
            self.limit.as_secs_f32()
        )
    }
}

impl std::error::Error for TimedOut {}

/// A tmux client whose output `pitwall` reads, stopped when it takes longer than `limit`.
struct Client {
    command: Command,
    input: Option<String>,
    limit: Duration,
}

impl Client {
    fn args<S: AsRef<std::ffi::OsStr>>(&mut self, args: impl IntoIterator<Item = S>) -> &mut Self {
        self.command.args(args);
        self
    }

    fn output(&mut self) -> Result<Output> {
        let deadline = Instant::now() + self.limit;
        let input = self.input.take();
        let mut child = self
            .command
            .stdin(if input.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let ended = collect(&mut child, input, deadline);
        if !matches!(ended, Ok(Some(_))) {
            stop(&mut child);
        }
        ended?.ok_or_else(|| {
            TimedOut {
                commands: self.command_names(),
                limit: self.limit,
            }
            .into()
        })
    }

    /// `set-option ; respawn-pane` for a command line of those two.
    fn command_names(&self) -> String {
        let args: Vec<_> = self
            .command
            .get_args()
            .map(|a| a.to_string_lossy())
            .collect();
        // After `-u` and the socket.
        let start = match args.get(1).map(AsRef::as_ref) {
            Some("-L" | "-S") => 3,
            _ => 1,
        };
        args.get(start..)
            .unwrap_or_default()
            .split(|a| a == ";")
            .filter_map(|c| c.first().map(AsRef::as_ref))
            .collect::<Vec<_>>()
            .join(" ; ")
    }
}

/// What `child` printed and how it ended, or `None` when `deadline` passed first. The threads are
/// never joined: what the child started may hold a pipe open past the deadline.
fn collect(child: &mut Child, input: Option<String>, deadline: Instant) -> Result<Option<Output>> {
    let stdout = read_all(child.stdout.take().context("no pipe from tmux")?);
    let stderr = read_all(child.stderr.take().context("no pipe from tmux")?);
    let written = child
        .stdin
        .take()
        .zip(input)
        .map(|(mut stdin, text)| in_thread(move || stdin.write_all(text.as_bytes())));

    let Some(stdout) = by(deadline, &stdout)? else {
        return Ok(None);
    };
    let Some(stderr) = by(deadline, &stderr)? else {
        return Ok(None);
    };
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            return Ok(None);
        }
        thread::sleep(EXIT_POLL);
    };
    // A tmux that failed may not have read its input: its own message says more.
    if let Some(written) = written.filter(|_| status.success()) {
        match by(deadline, &written).context("writing to tmux")? {
            Some(()) => {}
            None => return Ok(None),
        }
    }
    Ok(Some(Output {
        status,
        stdout,
        stderr,
    }))
}

fn read_all(mut pipe: impl Read + Send + 'static) -> Receiver<io::Result<Vec<u8>>> {
    in_thread(move || {
        let mut out = Vec::new();
        pipe.read_to_end(&mut out).map(|_| out)
    })
}

fn in_thread<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Receiver<T> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || tx.send(f()));
    rx
}

/// What the thread behind `rx` got, or `None` when `deadline` passes first.
fn by<T>(deadline: Instant, rx: &Receiver<io::Result<T>>) -> Result<Option<T>> {
    match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        Ok(got) => Ok(Some(got?)),
        Err(RecvTimeoutError::Timeout) => Ok(None),
        Err(e @ RecvTimeoutError::Disconnected) => Err(e).context("a thread stopped"),
    }
}

/// Only the client: the server is a process of its own, which may hold other agents.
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

/// Holds a pane open until an agent's own command replaces it.
const PLACEHOLDER: &str = "cat";

/// One tmux server. Every tmux call `pitwall` makes goes through `run`, so the socket a test picks
/// is honoured everywhere and no call can reach the default server by accident.
#[derive(Debug, Clone)]
pub struct Tmux {
    binary: PathBuf,
    socket: Option<Socket>,
    /// The workspace this server is reached for, which a start tags it with.
    owner: Option<String>,
    /// What starts the agents that need a key.
    launcher: Option<Launcher>,
}

#[derive(Debug, Clone, PartialEq)]
enum Socket {
    Name(String),
    Path(PathBuf),
}

/// One pane as `list-panes -a` reports it.
#[derive(Debug, Clone, PartialEq)]
pub struct Pane {
    pub session: String,
    /// 0 for a dead pane, whose process id is never read.
    pub pid: u32,
    /// The pane's process has exited or has closed its terminal.
    pub dead: bool,
    /// Its process is still the launcher, getting the agent's key.
    pub launching: bool,
}

impl Tmux {
    /// `socket` as in the config: empty for the default server, a path if it has a `/`, else a
    /// name. The binary is `$PITWALL_TMUX`, else the first `tmux` on PATH, else Homebrew's.
    pub fn new(socket: &str) -> Result<Self> {
        let binary = match env::var_os(app::env("TMUX")) {
            Some(b) => PathBuf::from(b),
            None => find_binary(env::var_os("PATH").as_deref(), FALLBACK_DIRS)
                .context("tmux not found on PATH, in /opt/homebrew/bin or /usr/local/bin")?,
        };
        Ok(Self {
            binary,
            socket: parse_socket(socket),
            owner: None,
            launcher: None,
        })
    }

    /// This handle reaches the server for workspace `name`.
    #[must_use]
    pub fn owned_by(mut self, name: &str) -> Self {
        self.owner = Some(name.to_owned());
        self
    }

    #[must_use]
    pub(crate) fn launching_with(mut self, launcher: Launcher) -> Self {
        self.launcher = Some(launcher);
        self
    }

    pub fn owner(&self) -> Option<&str> {
        self.owner.as_deref()
    }

    /// The command line prefix that reaches this server, for commands another program runs
    /// (a view pane's `tmux attach`, a Windows Terminal tab).
    pub fn prefix(&self) -> Vec<String> {
        let mut out = vec![self.binary.to_string_lossy().into_owned()];
        match &self.socket {
            Some(Socket::Name(n)) => out.extend(["-L".into(), n.clone()]),
            Some(Socket::Path(p)) => out.extend(["-S".into(), p.to_string_lossy().into_owned()]),
            None => {}
        }
        out
    }

    /// A tmux client for a command whose output `pitwall` reads. `-u` marks the client UTF-8:
    /// without it, a client whose `LC_ALL`, `LC_CTYPE` and `LANG` name no UTF-8 locale (unset, C,
    /// POSIX) and that runs outside tmux gets every byte outside printable ASCII back as `_`,
    /// tabs between format fields and the `é` of a folder alike. The server's own locale plays no
    /// part. `prefix` stays without it: an attach there draws on the user's terminal, which
    /// tmux's own check fits.
    fn command(&self) -> Client {
        let prefix = self.prefix();
        let mut command = Command::new(&prefix[0]);
        command.arg("-u").args(&prefix[1..]);
        Client {
            command,
            input: None,
            limit: TIME_LIMIT,
        }
    }

    /// Runs one tmux command and returns its stdout. A non-zero exit is an error that carries
    /// the arguments and tmux's own message. One that hangs is stopped, and an error too.
    pub fn run<S: AsRef<str>>(&self, args: &[S]) -> Result<String> {
        self.run_with_input(args, None)
    }

    /// `run`, with `input` written to tmux's stdin.
    fn run_with_input<S: AsRef<str>>(&self, args: &[S], input: Option<&str>) -> Result<String> {
        let args: Vec<&str> = args.iter().map(AsRef::as_ref).collect();
        let mut client = self.command();
        client.input = input.map(str::to_owned);
        let out = client
            .args(&args)
            .output()
            .with_context(|| format!("running {}", self.binary.display()))?;
        if !out.status.success() {
            return Err(Failed {
                args: args.join(" "),
                stderr: String::from_utf8_lossy(&out.stderr).trim().to_owned(),
            }
            .into());
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    /// `run` for a command that starts a process in a pane (`new-session`, `respawn-pane`).
    /// On macOS, opening a pseudo-terminal sometimes fails for an instant with `ENXIO` while other
    /// programs open and close theirs: tmux 3.8 with 2 or 3 loops of start and stop at once, no
    /// limit reached (`kern.tty.ptmx_max` was 511). tmux words it `fork failed: Device not
    /// configured`, or `fork failed: Unknown error: -6` when the kernel hands back the raw code.
    /// Those two messages, and only them, are tried again.
    ///
    /// Trying again is safe because tmux has not started anything when it fails there: the
    /// failure is in `fdforkpty`, before any child exists. `new-session` has destroyed the session
    /// it was making, so the next try makes it from nothing (a leftover would be `duplicate
    /// session`, an error that stays). `respawn-pane -k` has already ended the old process, as it
    /// would on success, and left the pane with no process (`fd` -1): the next try finds nothing
    /// to kill and starts the new one. No attempt can start a second process or end a new one.
    fn run_starting<S: AsRef<str>>(&self, args: &[S]) -> Result<String> {
        let mut delays = PTY_RETRY_DELAYS.iter();
        loop {
            match self.run(args) {
                Err(e) if is_pty_unavailable(&e) => match delays.next() {
                    Some(delay) => std::thread::sleep(*delay),
                    None => return Err(e),
                },
                result => return result,
            }
        }
    }

    /// Whether a session of exactly this name exists. `=` stops tmux from matching a prefix,
    /// so E1 never answers for E10.
    pub fn has_session(&self, name: &str) -> Result<bool> {
        let out = self
            .command()
            .args(["has-session", "-t", &format!("={name}")])
            .output()
            .with_context(|| format!("running {}", self.binary.display()))?;
        if out.status.success() {
            return Ok(true);
        }
        let stderr = String::from_utf8_lossy(&out.stderr);
        if is_absent(&stderr) {
            return Ok(false);
        }
        bail!("tmux has-session -t ={name} failed: {}", stderr.trim())
    }

    /// Every pane of every session, in one call. No server running, or one that is closing, means
    /// no panes.
    pub fn list_panes(&self) -> Result<Vec<Pane>> {
        let out = self
            .command()
            .args(["list-panes", "-a", "-F", &panes_format()])
            .output()
            .with_context(|| format!("running {}", self.binary.display()))?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            if has_no_sessions(&stderr) {
                return Ok(Vec::new());
            }
            bail!("tmux list-panes failed: {}", stderr.trim());
        }
        parse_panes(&String::from_utf8_lossy(&out.stdout))
    }

    /// What tmux runs in `name`'s pane for `command`: the launcher when the agent needs a key, else
    /// the command as it is, which tmux gives to a shell. The mark is the launcher's.
    fn pane_argv(&self, name: &str, command: &str) -> Result<(Vec<String>, Option<Mark>)> {
        let launched = match &self.launcher {
            Some(l) => l.argv(name, command)?,
            None => None,
        };
        Ok(match launched {
            Some((argv, mark)) => (argv, Some(mark)),
            None => (vec![command.into()], None),
        })
    }

    /// A detached session in `dir`, with `env` set and `remain-on-exit` on, that runs no agent
    /// and so no launcher: its pane waits until `respawn` gives it the agent's command.
    pub fn hold_session(&self, name: &str, dir: &Path, env: &[(String, String)]) -> Result<()> {
        let mut args: Vec<String> =
            vec!["new-session".into(), "-d".into(), "-s".into(), name.into()];
        args.extend(["-c".into(), dir.to_string_lossy().into_owned()]);
        for (k, v) in env {
            args.extend(["-e".into(), format!("{k}={v}")]);
        }
        args.push(PLACEHOLDER.into());
        self.run_starting(&args)?;
        self.set_window_option(name, "remain-on-exit", "on")
    }

    /// A detached session running `command` in `dir`, with `env` set and `remain-on-exit` on,
    /// so a restart has a pane left to respawn. The session starts on a placeholder that waits,
    /// and the command replaces it once the option is set: a command that exits at once would
    /// otherwise take the session with it before the option lands.
    pub fn new_session(
        &self,
        name: &str,
        dir: &Path,
        env: &[(String, String)],
        command: &str,
    ) -> Result<()> {
        // Made first: a refusal must not leave a session on the placeholder.
        let (argv, mark) = self.pane_argv(name, &exec_form(command))?;
        self.hold_session(name, dir, env)?;
        self.respawn_argv(name, dir, env, argv, mark.as_ref())
    }

    /// Ends the running process and starts `command` again in the same pane, through the launcher
    /// when the agent needs a key.
    pub fn respawn(
        &self,
        name: &str,
        dir: &Path,
        env: &[(String, String)],
        command: &str,
    ) -> Result<()> {
        let (argv, mark) = self.pane_argv(name, &exec_form(command))?;
        self.respawn_argv(name, dir, env, argv, mark.as_ref())
    }

    /// The pane the agent's session was made with. A pane's id only grows while the server lives,
    /// so it is the lowest, whichever pane or window the user has split off or made active since.
    pub(crate) fn own_pane(&self, name: &str) -> Result<String> {
        let session = format!("={name}");
        let panes = self.run(&["list-panes", "-s", "-t", &session, "-F", "#{pane_id}"])?;
        let id = panes
            .lines()
            .filter_map(|id| id.strip_prefix('%')?.parse::<u32>().ok())
            .min()
            .with_context(|| format!("tmux lists no pane of {name}"))?;
        Ok(format!("={name}:.%{id}"))
    }

    /// Ends the agent's process and leaves the pane waiting for `respawn`, for a kind that must
    /// change something in the pane between the two. No launcher runs, so no key command does, but
    /// an agent that needs a key is marked from here on.
    pub(crate) fn hold_pane(&self, name: &str, dir: &Path) -> Result<()> {
        let (_, mark) = self.pane_argv(name, PLACEHOLDER)?;
        self.respawn_argv(name, dir, &[], vec![PLACEHOLDER.into()], mark.as_ref())
    }

    /// Respawns the agent's own pane and sets `mark`, or drops the one a launcher left when there is
    /// none, in one tmux command line: no other start can come between a mark and its launcher,
    /// which would then not know the mark and end. A mark goes first, since the old screen may hold
    /// an idle mark, and is dropped last, since the respawn ends a launcher that could still set
    /// it. A try that fails for lack of a pty is worded as with the respawn alone, tmux runs nothing
    /// after it, and the next one sets the same mark.
    ///
    /// The history goes too: an idle mark of the old agent in it would prove the new one idle until
    /// that one draws, and a brief would be pasted too early. In the same line, so nobody reads the
    /// pane in between. What was visible, the alternate screen included, tmux drops itself.
    fn respawn_argv(
        &self,
        name: &str,
        dir: &Path,
        env: &[(String, String)],
        argv: Vec<String>,
        mark: Option<&Mark>,
    ) -> Result<()> {
        let pane = self.own_pane(name)?;
        let mut args: Vec<String> = Vec::new();
        if let Some(mark) = mark {
            args.extend(["set-option".into(), "-t".into(), target(name)]);
            args.extend([LAUNCHING.into(), mark.to_string(), ";".into()]);
        }
        args.extend(["respawn-pane".into(), "-k".into(), "-t".into()]);
        args.push(pane.clone());
        args.extend(["-c".into(), dir.to_string_lossy().into_owned()]);
        for (k, v) in env {
            args.extend(["-e".into(), format!("{k}={v}")]);
        }
        args.extend(argv);
        args.extend([";", "clear-history", "-t"].map(String::from));
        args.push(pane);
        if mark.is_none() {
            args.extend([";", "set-option", "-u", "-t"].map(String::from));
            args.extend([target(name), LAUNCHING.into()]);
        }
        self.run_starting(&args).map(drop)
    }

    pub fn kill_session(&self, name: &str) -> Result<()> {
        self.run(&["kill-session", "-t", &format!("={name}")])
            .map(drop)
    }

    /// The last `lines` lines of the session's active pane.
    pub fn capture(&self, name: &str, lines: u32) -> Result<String> {
        self.run(&[
            "capture-pane",
            "-p",
            "-t",
            &target(name),
            "-S",
            &format!("-{lines}"),
        ])
    }

    /// Types `text` literally, then Enter.
    pub fn type_line(&self, name: &str, text: &str) -> Result<()> {
        self.run(&["send-keys", "-t", &target(name), "-l", text])?;
        self.press_enter(name)
    }

    pub fn press_enter(&self, name: &str) -> Result<()> {
        self.run(&["send-keys", "-t", &target(name), "Enter"])
            .map(drop)
    }

    /// One format of the session's active pane, such as `#{pane_in_mode}`.
    pub fn pane_format(&self, name: &str, format: &str) -> Result<String> {
        let out = self.run(&["display-message", "-p", "-t", &target(name), format])?;
        Ok(out.trim_end_matches('\n').to_string())
    }

    /// Pastes `text` into the session through a buffer of its own, named `buffer`, as a
    /// bracketed paste (`-p`), so a program that asked for one takes newlines as text rather
    /// than Enter. The buffer goes with the paste (`-d`), or is deleted when the paste fails, so
    /// it never lingers for a later `paste-buffer` to pick up. The text goes through stdin, so
    /// what is pasted is exactly what the caller checked.
    pub fn paste_text(&self, name: &str, buffer: &str, text: &str) -> Result<()> {
        self.run_with_input(&["load-buffer", "-b", buffer, "-"], Some(text))?;
        let pasted = self.run(&[
            "paste-buffer",
            "-p",
            "-d",
            "-b",
            buffer,
            "-t",
            &target(name),
        ]);
        if let Err(e) = pasted {
            return match self.run(&["delete-buffer", "-b", buffer]) {
                Ok(_) => Err(e),
                Err(d) => Err(e.context(format!("and the buffer {buffer} stayed: {d:#}"))),
            };
        }
        Ok(())
    }

    pub fn set_window_option(&self, name: &str, option: &str, value: &str) -> Result<()> {
        self.run(&["set-option", "-w", "-t", &target(name), option, value])
            .map(drop)
    }

    /// A session option, such as a user option (`@name`), which survives a respawn.
    pub fn set_session_option(&self, name: &str, option: &str, value: &str) -> Result<()> {
        self.run(&["set-option", "-t", &target(name), option, value])
            .map(drop)
    }

    /// The session's own value of an option, `None` when the session takes the global one. Unlike
    /// `session_option`, a value set to the empty string is `Some("")`.
    pub fn local_option(&self, name: &str, option: &str) -> Result<Option<String>> {
        let listed = self.run(&["show-options", "-q", "-t", &target(name), option])?;
        if listed.trim().is_empty() {
            return Ok(None);
        }
        let value = self.run(&["show-options", "-v", "-q", "-t", &target(name), option])?;
        Ok(Some(value.trim_end_matches('\n').to_string()))
    }

    /// Drops the session's own value, so the global one applies again.
    pub fn unset_session_option(&self, name: &str, option: &str) -> Result<()> {
        self.run(&["set-option", "-u", "-t", &target(name), option])
            .map(drop)
    }

    /// `None` when the option was never set.
    pub fn session_option(&self, name: &str, option: &str) -> Result<Option<String>> {
        let out = self.run(&["show-options", "-v", "-q", "-t", &target(name), option])?;
        let value = out.trim_end_matches('\n');
        Ok((!value.is_empty()).then(|| value.to_string()))
    }

    /// A global option of the server, such as a user option (`@name`). `None` when it is unset or
    /// no server runs: reading never starts one.
    pub fn global_option(&self, option: &str) -> Result<Option<String>> {
        let out = self
            .command()
            .args(["show-options", "-g", "-v", "-q", option])
            .output()
            .with_context(|| format!("running {}", self.binary.display()))?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            if has_no_sessions(&stderr) {
                return Ok(None);
            }
            bail!("tmux show-options -g {option} failed: {}", stderr.trim());
        }
        let out = String::from_utf8_lossy(&out.stdout);
        let value = out.trim_end_matches('\n');
        Ok((!value.is_empty()).then(|| value.to_string()))
    }

    /// Sets a global option on a running server; tmux does not start one for this.
    pub fn set_global_option(&self, option: &str, value: &str) -> Result<()> {
        self.run(&["set-option", "-g", option, value]).map(drop)
    }

    /// Whether the current process runs inside this exact tmux server (not just any tmux server).
    /// `$TMUX` starts with the outer server's socket path before the first comma.
    pub fn is_current_server(&self) -> bool {
        let Some(env_tmux) = env::var_os("TMUX").filter(|v| !v.is_empty()) else {
            return false;
        };
        let env_str = env_tmux.to_string_lossy();
        let Some(env_socket) = env_str.split(',').next().filter(|s| !s.is_empty()) else {
            return false;
        };
        let Ok(server_socket) = self.run(&["display-message", "-p", "#{socket_path}"]) else {
            return false;
        };
        same_socket(Path::new(env_socket), Path::new(server_socket.trim()))
    }
}

fn same_socket(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

fn parse_socket(s: &str) -> Option<Socket> {
    match s {
        "" => None,
        s if s.contains('/') => Some(Socket::Path(s.into())),
        s => Some(Socket::Name(s.into())),
    }
}

/// The session's current window, matched exactly.
fn target(name: &str) -> String {
    format!("={name}:")
}

/// Whether tmux's message means that the server has no sessions: none runs, or it is closing. A
/// server closes once its last session ends, but it answers until its last client has left.
/// Anything else, such as a socket that may not be opened, is a failure and not an answer.
fn has_no_sessions(stderr: &str) -> bool {
    let message = stderr.trim();
    match message {
        // No session is left for a target to fall back on, whatever target was asked for.
        "no current target"
        // The server went away with this client connected: by `kill-server`, or on its own,
        // before it read the command.
        | "server exited"
        | "server exited unexpectedly" => true,
        _ => {
            message.starts_with("no server running on ")
                || (message.starts_with("error connecting to ")
                    && message.ends_with("(No such file or directory)"))
        }
    }
}

fn is_absent(stderr: &str) -> bool {
    has_no_sessions(stderr) || stderr.trim().starts_with("can't find session: ")
}

/// First words that are not a program, so `exec` before them would fail or change what runs: the
/// builtins and reserved words of sh, bash, zsh and dash that are made of plain characters (`[` and
/// `{` are not), and two programs that only start another one.
#[rustfmt::skip] // One word per line otherwise.
const NOT_PROGRAMS: &[&str] = &[
    ".", ":", "alias", "autoload", "bg", "bind", "bindkey", "break", "builtin", "bye", "caller",
    "case", "cd", "chdir", "command", "compadd", "comparguments", "compcall", "compctl",
    "compdescribe", "compfiles", "compgen", "compgroups", "complete", "compopt", "compquote",
    "compset", "comptags", "comptry", "compvalues", "continue", "coproc", "declare", "dirs",
    "disable", "disown", "do", "done", "echo", "echotc", "echoti", "elif", "else", "emulate",
    "enable", "end", "env", "esac", "eval", "exec", "exit", "export", "false", "fc", "fg", "fi",
    "float", "for", "foreach", "function", "functions", "getln", "getopts", "hash", "help",
    "history", "if", "in", "integer", "jobs", "kill", "let", "limit", "local", "log", "logout",
    "mapfile", "nocorrect", "noglob", "nohup", "popd", "print", "printf", "private", "pushd",
    "pushln", "pwd", "r", "read", "readarray", "readonly", "rehash", "repeat", "return", "sched",
    "select", "set", "setopt", "shift", "shopt", "source", "suspend", "test", "then", "time",
    "times", "trap", "true", "ttyctl", "type", "typeset", "ulimit", "umask", "unalias",
    "unfunction", "unhash", "unlimit", "unset", "unsetopt", "until", "vared", "wait", "whence",
    "where", "which", "while", "zcompile", "zformat", "zle", "zmodload", "zparseopts",
    "zregexparse", "zstyle",
];

/// `command` with `exec ` before it when it is a simple command: words of plain characters, the
/// first a program's name. The shell tmux runs it with then becomes the agent, instead of staying
/// as its parent: the pane's process is the agent's (a `sessions/<pid>.json` that names it matches
/// the pane), and where that shell is dash, `pane_current_command` is not `sh`. Anything else (a
/// `cd x && agent`, `VAR=1 agent`, a leading `exec`, quotes, `;`, a pipe) is left as it is: a
/// prefix there could change what runs. When in doubt, no prefix.
fn exec_form(command: &str) -> String {
    let plain = |c: char| {
        c.is_ascii_alphanumeric()
            || matches!(c, '/' | '_' | '.' | '-' | '+' | ',' | ':' | '@' | '%' | '=')
    };
    let words: Vec<&str> = command.split(' ').collect();
    let first = words[0];
    let simple = !command.is_empty()
        && command.chars().all(|c| c == ' ' || plain(c))
        && words.iter().all(|w| !w.is_empty())
        && !first.contains('=')
        && !first.starts_with('-')
        && !NOT_PROGRAMS.contains(&first);
    if simple {
        format!("exec {command}")
    } else {
        command.to_string()
    }
}

/// The `list-panes` format: the numbers first, the session's name last, a space between. In the C
/// locale tmux rewrites a tab, or any byte outside printable ASCII, to `_`; a space always
/// stays. The name goes last so that it may hold a space itself: the fields before it cannot.
fn panes_format() -> String {
    format!("#{{pane_pid}} #{{pane_dead}} #{{?{LAUNCHING},1,0}} #{{session_name}}")
}

fn parse_panes(out: &str) -> Result<Vec<Pane>> {
    out.lines()
        .filter(|l| !l.is_empty())
        .map(|line| {
            let mut f = line.splitn(4, ' ');
            let (Some(pid), Some(dead), Some(launching), Some(session)) =
                (f.next(), f.next(), f.next(), f.next())
            else {
                bail!("unexpected list-panes line {line:?}");
            };
            // tmux leaves the pid out once the pane's terminal is closed, but calls the pane dead
            // only after it has also collected the exit status. In between it is as good as dead.
            let dead = dead == "1" || pid.is_empty();
            let pid = if pid.is_empty() {
                0
            } else {
                pid.parse()
                    .with_context(|| format!("pane pid in {line:?}"))?
            };
            Ok(Pane {
                session: session.into(),
                pid,
                dead,
                launching: launching == "1" && !dead,
            })
        })
        .collect()
}

/// Whether tmux's whole message is that it could not open a pseudo-terminal, as `new-session` or
/// `respawn-pane` word it, with either text the kernel's `ENXIO` comes out as. Anything else, or
/// the same words with more around them, is not.
fn is_pty_unavailable(error: &anyhow::Error) -> bool {
    error.downcast_ref::<Failed>().is_some_and(|f| {
        ["create window failed: ", "respawn pane failed: "]
            .iter()
            .filter_map(|prefix| f.stderr.strip_prefix(prefix))
            .any(|cause| {
                matches!(
                    cause,
                    "fork failed: Device not configured" | "fork failed: Unknown error: -6"
                )
            })
    })
}

fn find_binary(path_var: Option<&std::ffi::OsStr>, fallback: &[&str]) -> Option<PathBuf> {
    let on_path = path_var.into_iter().flat_map(env::split_paths);
    on_path
        .chain(fallback.iter().map(PathBuf::from))
        .map(|dir| dir.join("tmux"))
        .find(|p| p.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use std::ffi::OsString;

    #[test]
    fn parses_panes() {
        let panes = parse_panes("123 0 1 E1\n 1 1 W2\n").unwrap();
        assert_eq!(
            panes,
            vec![
                Pane {
                    session: "E1".into(),
                    pid: 123,
                    dead: false,
                    launching: true
                },
                Pane {
                    session: "W2".into(),
                    pid: 0,
                    dead: true,
                    launching: false
                },
            ]
        );
    }

    #[test]
    fn a_simple_command_gets_exec_and_nothing_else_does() {
        for (command, want) in [
            ("claude -n E1", Some("exec claude -n E1")),
            (
                "/opt/x/bin/agent --model=a-b_c.1",
                Some("exec /opt/x/bin/agent --model=a-b_c.1"),
            ),
            ("agent", Some("exec agent")),
            ("cd x && agent", None),
            ("VAR=1 agent", None),
            ("exec agent", None),
            ("agent 'two words'", None),
            ("agent \"x\"", None),
            ("agent; other", None),
            ("agent | tee log", None),
            ("agent > log", None),
            ("agent $HOME", None),
            ("agent &", None),
            ("agent  x", None),
            (" agent", None),
            ("agent ", None),
            ("agent\nother", None),
            ("agent\tx", None),
            ("cd x", None),
            ("if true", None),
            (". ./agent.sh", None),
            ("source ./agent.sh", None),
            (": agent", None),
            ("trap - INT", None),
            ("ulimit -n 4096", None),
            ("umask 077", None),
            ("noglob agent", None),
            ("nocorrect agent", None),
            ("then agent", None),
            ("repeat 3 agent", None),
            ("chdir x", None),
            ("setopt noglob", None),
            ("shopt -s extglob", None),
            ("./agent.sh", Some("exec ./agent.sh")),
            (".agent", Some("exec .agent")),
            ("-agent", None),
            ("", None),
        ] {
            let got = exec_form(command);
            assert_eq!(
                got,
                want.map_or_else(|| command.to_string(), String::from),
                "{command:?}"
            );
        }
    }

    #[test]
    fn a_session_name_may_hold_spaces_and_what_looks_like_fields() {
        let panes = parse_panes("7 0 0 my agent 1 0\n").unwrap();
        assert_eq!(panes[0].session, "my agent 1 0");
        assert_eq!(panes[0].pid, 7);
    }

    /// With no locale variable at all, tmux 3.x keeps a space in a format; it rewrites a tab to `_`
    /// when its client is not UTF-8 (`-u` missing), which is how Linux CI failed. Runs the real
    /// format without `-u`, the worst case, on a server of its own.
    #[test]
    fn the_panes_format_survives_a_host_with_no_locale() {
        let Some(tmux) = find_binary(env::var_os("PATH").as_deref(), FALLBACK_DIRS) else {
            eprintln!("skipped: tmux is not installed");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("sock");
        let run = |args: &[&str]| {
            let mut cmd = std::process::Command::new(&tmux);
            for k in ["LANG", "LC_ALL", "LC_CTYPE", "TMUX"] {
                cmd.env_remove(k);
            }
            cmd.arg("-S").arg(&socket).args(args).output().unwrap()
        };
        let made = run(&["new-session", "-d", "-s", "E1 x", "sleep 30"]);
        assert!(
            made.status.success(),
            "{}",
            String::from_utf8_lossy(&made.stderr)
        );
        let listed = run(&["list-panes", "-a", "-F", &panes_format()]);
        run(&["kill-server"]);
        let panes = parse_panes(&String::from_utf8_lossy(&listed.stdout)).unwrap();
        assert_eq!(panes.len(), 1);
        assert_eq!(panes[0].session, "E1 x");
        assert!(panes[0].pid > 0 && !panes[0].dead);
    }

    #[test]
    fn a_bad_pane_line_is_an_error() {
        assert!(parse_panes("not-a-pid 0 0 E1\n").is_err());
        assert!(parse_panes("1 E1\n").is_err());
    }

    #[test]
    fn socket_names_and_paths() {
        let t = |s: &str| {
            Tmux {
                binary: "tmux".into(),
                socket: parse_socket(s),
                owner: None,
                launcher: None,
            }
            .prefix()
        };
        assert_eq!(t(""), vec!["tmux"]);
        assert_eq!(t("pitwall-test"), vec!["tmux", "-L", "pitwall-test"]);
        assert_eq!(t("/tmp/x/sock"), vec!["tmux", "-S", "/tmp/x/sock"]);
    }

    #[test]
    fn every_command_client_is_utf8_whatever_the_locale() {
        let tmux = Tmux {
            binary: "tmux".into(),
            socket: parse_socket("pitwall-test"),
            owner: None,
            launcher: None,
        };
        let args: Vec<_> = tmux
            .command()
            .command
            .get_args()
            .map(ToOwned::to_owned)
            .collect();
        assert_eq!(args, ["-u", "-L", "pitwall-test"]);
    }

    #[test]
    fn finds_tmux_on_path_then_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let fallback = tempfile::tempdir().unwrap();
        std::fs::write(fallback.path().join("tmux"), "").unwrap();
        let fb = fallback.path().to_str().unwrap();

        let empty = OsString::from(dir.path());
        assert_eq!(
            find_binary(Some(&empty), &[fb]),
            Some(fallback.path().join("tmux"))
        );

        std::fs::write(dir.path().join("tmux"), "").unwrap();
        assert_eq!(
            find_binary(Some(&empty), &[fb]),
            Some(dir.path().join("tmux"))
        );

        assert_eq!(find_binary(None, &[]), None);
    }

    #[test]
    fn a_pane_without_a_pid_is_dead_whether_or_not_tmux_says_so_yet() {
        for line in [" 1 0 E1\n", " 0 0 E1\n"] {
            let panes = parse_panes(line).unwrap();
            assert!(panes[0].dead, "{line:?}");
            assert_eq!(panes[0].pid, 0, "{line:?}");
        }
    }

    #[test]
    fn only_tmux_messages_about_no_sessions_mean_no_sessions() {
        for message in [
            "no server running on /tmp/x/sock\n",
            "error connecting to /tmp/x/sock (No such file or directory)\n",
            "no current target\n",
            "server exited\n",
            "server exited unexpectedly\n",
        ] {
            assert!(has_no_sessions(message), "{message:?}");
            assert!(is_absent(message), "{message:?}");
        }
        for message in [
            "",
            "error connecting to /tmp/x/sock (Permission denied)\n",
            "error connecting to /tmp/x/sock (File name too long)\n",
            "access not allowed\n",
            "no current client\n",
            "can't find window: no current target\n",
            "unknown command: server exited\n",
        ] {
            assert!(!has_no_sessions(message), "{message:?}");
            assert!(!is_absent(message), "{message:?}");
        }
        assert!(is_absent("can't find session: E1\n"));
        assert!(!has_no_sessions("can't find session: E1\n"));
    }

    /// What a stand-in answers when it is asked for the agent's own pane.
    const LISTS_A_PANE: &str = r#"case "$*" in *list-panes*) echo %0; exit ;; esac"#;

    /// A tmux stand-in that fails with `message` its first `failures` calls, then succeeds. The
    /// number of calls it got, without the ones that list panes, is in `calls`.
    fn flaky_tmux(failures: u32, message: &str) -> (tempfile::TempDir, Tmux) {
        let dir = tempfile::tempdir().unwrap();
        let body = format!(
            r#"{LISTS_A_PANE}
n=$(cat "$0.calls" 2>/dev/null || echo 0); echo $((n+1)) > "$0.calls"
if [ "$n" -lt {failures} ]; then echo '{message}' >&2; exit 1; fi"#
        );
        let tmux = stand_in(&dir, &body);
        (dir, tmux)
    }

    /// A tmux stand-in in `dir` that runs `body` in a shell.
    fn stand_in(dir: &tempfile::TempDir, body: &str) -> Tmux {
        let path = dir.path().join("tmux");
        // A child writes the script: see `write_program` in the github tests.
        let written = Command::new("/bin/sh")
            .args([
                "-c",
                r#"printf '#!/bin/sh\n%s\n' "$2" > "$1" && chmod 700 "$1""#,
                "sh",
            ])
            .arg(&path)
            .arg(body)
            .status()
            .unwrap();
        assert!(written.success());
        Tmux {
            binary: path,
            socket: None,
            owner: None,
            launcher: None,
        }
    }

    fn calls(dir: &tempfile::TempDir) -> u32 {
        std::fs::read_to_string(dir.path().join("tmux.calls"))
            .unwrap()
            .trim()
            .parse()
            .unwrap()
    }

    const NO_PTY: &str = "respawn pane failed: fork failed: Device not configured";

    #[test]
    fn a_pane_start_that_fails_once_for_lack_of_a_pty_is_tried_again() {
        let (dir, tmux) = flaky_tmux(1, NO_PTY);
        tmux.respawn("E1", Path::new("/home/x"), &[], "agent")
            .unwrap();
        assert_eq!(calls(&dir), 2);

        let (dir, tmux) = flaky_tmux(
            2,
            "create window failed: fork failed: Device not configured",
        );
        tmux.new_session("E1", Path::new("/home/x"), &[], "agent")
            .unwrap();
        // `cat` is tried three times, then the option is set and the agent is respawned.
        assert_eq!(calls(&dir), 5);
    }

    /// Every try sets the mark of the launcher it starts, in the same call, and it is one mark.
    #[test]
    fn a_second_try_starts_the_launcher_of_the_mark_that_is_set() {
        let home = Path::new("/home/x");
        for start in [Tmux::respawn, Tmux::new_session] {
            let dir = tempfile::tempdir().unwrap();
            let log = dir.path().join("tmux.log");
            let body = format!(
                r#"{LISTS_A_PANE}
echo "$*" >> "$0.log"
case "$*" in *respawn-pane*) [ -e "$0.once" ] || {{ : > "$0.once"; echo '{NO_PTY}' >&2; exit 1; }} ;; esac"#
            );
            let tmux = stand_in(&dir, &body);
            let mut config = Config::from_toml(
                "[kind.generic.repl]\nprefix = \"R\"\ndir = \"/w\"\ncommand = \"repl\"\n\
                 secret_env = { A_KEY = [\"echo\", \"dummy\"] }\n",
                home,
            )
            .unwrap();
            let tmux = tmux.launching_with(Launcher::new(
                &mut config,
                Some(Path::new("/home/x/acme.toml")),
            ));
            start(&tmux, "R1", home, &[], "repl").unwrap();

            let log = std::fs::read_to_string(log).unwrap();
            let after = |line: &str, before: &str| {
                let rest = line.split_once(before).unwrap().1;
                rest.split(' ').next().unwrap().to_owned()
            };
            let set = format!("set-option -t =R1: {LAUNCHING} ");
            let tries: Vec<&str> = log.lines().filter(|l| l.contains(&set)).collect();
            assert_eq!(tries.len(), 2, "{log}");
            assert_eq!(tries[0], tries[1]);
            assert_eq!(after(tries[0], &set), after(tries[0], "--mark "));
        }
    }

    #[test]
    fn both_texts_of_enxio_in_both_commands_are_tried_again() {
        for cause in ["Device not configured", "Unknown error: -6"] {
            for prefix in ["create window failed", "respawn pane failed"] {
                let (dir, tmux) = flaky_tmux(1, &format!("{prefix}: fork failed: {cause}"));
                tmux.respawn("E1", Path::new("/home/x"), &[], "agent")
                    .unwrap();
                assert_eq!(calls(&dir), 2, "{prefix}: {cause}");
            }
        }
    }

    #[test]
    fn a_pane_start_that_always_fails_for_lack_of_a_pty_gives_up_with_tmuxs_message() {
        let (dir, tmux) = flaky_tmux(u32::MAX, NO_PTY);
        let err = tmux
            .respawn("E1", Path::new("/home/x"), &[], "agent")
            .unwrap_err();
        assert!(err.to_string().ends_with(NO_PTY), "{err}");
        assert_eq!(
            calls(&dir),
            1 + u32::try_from(PTY_RETRY_DELAYS.len()).unwrap()
        );
    }

    #[test]
    fn any_other_failure_of_a_pane_start_is_an_error_at_once() {
        for message in [
            "respawn pane failed: pane E1:0.0 still active",
            "create window failed: fork failed: Resource temporarily unavailable",
            "respawn pane failed: fork failed: Device not configured (again)",
            "respawn pane failed: fork failed: Unknown error: -60",
            "respawn pane failed: fork failed: Unknown error: 6",
            "fork failed: Device not configured",
            "duplicate session: E1",
        ] {
            let (dir, tmux) = flaky_tmux(u32::MAX, message);
            assert!(tmux.respawn("E1", Path::new("/home/x"), &[], "a").is_err());
            assert_eq!(calls(&dir), 1, "{message}");
        }
    }

    #[test]
    fn only_a_pane_start_is_tried_again() {
        let (dir, tmux) = flaky_tmux(u32::MAX, NO_PTY);
        assert!(tmux.run(&["kill-session", "-t", "=E1"]).is_err());
        assert_eq!(calls(&dir), 1);
    }

    /// `body` run by a client that may take `limit`.
    fn output_within(limit: Duration, body: &str, args: &[&str]) -> Result<Output> {
        let dir = tempfile::tempdir().unwrap();
        let mut client = stand_in(&dir, body).command();
        client.limit = limit;
        client.args(args).output()
    }

    #[test]
    fn a_tmux_that_hangs_is_stopped_and_named_without_its_arguments() {
        // The second leaves a child that holds the pipes, the third closes them.
        for body in ["exec sleep 30", "sleep 30", "exec sleep 30 >&- 2>&-"] {
            let start = Instant::now();
            let limit = Duration::from_millis(500);
            let args = [
                "set-option",
                "@x",
                "1",
                ";",
                "respawn-pane",
                "-e",
                "A=dummy",
            ];
            let e = output_within(limit, body, &args).unwrap_err().to_string();
            assert!(start.elapsed() < Duration::from_secs(10), "{body}");
            assert!(e.contains("tmux set-option ; respawn-pane did not"), "{e}");
            assert!(e.contains("kill -9") && !e.contains("dummy"), "{e}");
        }
    }

    #[test]
    fn a_timed_out_command_is_named_after_the_socket() {
        for socket in ["", "acme", "/tmp/x/sock"] {
            let tmux = Tmux {
                binary: "tmux".into(),
                socket: parse_socket(socket),
                owner: None,
                launcher: None,
            };
            let mut client = tmux.command();
            client.args(["new-session", "-d"]);
            assert_eq!(client.command_names(), "new-session", "{socket:?}");
        }
    }

    /// More than a pipe holds, both ways at once.
    #[test]
    fn a_long_input_and_output_do_not_block_each_other() {
        let dir = tempfile::tempdir().unwrap();
        let text = "x".repeat(1 << 20);
        let out = stand_in(&dir, "exec cat").run_with_input(&["load-buffer"], Some(&text));
        assert!(out.unwrap() == text);
        // One that fails unread is reported by its own message, not by the broken pipe.
        let failing = stand_in(&dir, "echo no such buffer >&2; exit 1");
        let e = failing.run_with_input(&["load-buffer"], Some(&text));
        assert!(e.unwrap_err().to_string().ends_with("no such buffer"));
    }

    #[test]
    fn a_respawn_without_a_mark_drops_it_in_the_same_command_line() {
        let dir = tempfile::tempdir().unwrap();
        let body = format!("{LISTS_A_PANE}\necho \"$*\" >> \"$0.log\"");
        let tmux = stand_in(&dir, &body);
        tmux.respawn("E1", Path::new("/w"), &[], "agent").unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join("tmux.log")).unwrap(),
            format!(
                "-u respawn-pane -k -t =E1:.%0 -c /w exec agent ; clear-history -t =E1:.%0 ; \
                 set-option -u -t =E1: {LAUNCHING}\n"
            )
        );
    }
}
