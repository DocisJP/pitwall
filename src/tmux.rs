use std::env;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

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
    fn command(&self) -> Command {
        let prefix = self.prefix();
        let mut cmd = Command::new(&prefix[0]);
        cmd.arg("-u").args(&prefix[1..]);
        cmd
    }

    /// Runs one tmux command and returns its stdout. A non-zero exit is an error that carries
    /// the arguments and tmux's own message.
    pub fn run<S: AsRef<str>>(&self, args: &[S]) -> Result<String> {
        self.run_with_input(args, None)
    }

    /// `run`, with `input` written to tmux's stdin.
    fn run_with_input<S: AsRef<str>>(&self, args: &[S], input: Option<&str>) -> Result<String> {
        let args: Vec<&str> = args.iter().map(AsRef::as_ref).collect();
        let mut child = self
            .command()
            .args(&args)
            .stdin(if input.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("running {}", self.binary.display()))?;
        if let (Some(text), Some(mut stdin)) = (input, child.stdin.take()) {
            stdin
                .write_all(text.as_bytes())
                .with_context(|| format!("writing to tmux {}", args.join(" ")))?;
        }
        let out = child
            .wait_with_output()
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
        let (argv, mark) = self.pane_argv(name, command)?;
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
        let (argv, mark) = self.pane_argv(name, command)?;
        self.respawn_argv(name, dir, env, argv, mark.as_ref())?;
        if mark.is_some() {
            return Ok(());
        }
        // Left by a launcher, when the config no longer has a `secret_env`. After the respawn,
        // which ends a launcher that could still set it.
        self.unset_session_option(name, LAUNCHING)
    }

    /// Ends the agent's process and leaves the pane waiting for `respawn`, for a kind that must
    /// change something in the pane between the two. No launcher runs, so no key command does, but
    /// an agent that needs a key is marked from here on.
    pub(crate) fn hold_pane(&self, name: &str, dir: &Path) -> Result<()> {
        let (_, mark) = self.pane_argv(name, PLACEHOLDER)?;
        self.respawn_argv(name, dir, &[], vec![PLACEHOLDER.into()], mark.as_ref())
    }

    /// Sets `mark`, when there is one, and respawns the pane in one tmux command line: no other
    /// start can come between a mark and its launcher, which would then not know the mark and end.
    /// The mark goes first, since the old screen may hold an idle mark. A try that fails for lack
    /// of a pty is worded as with the respawn alone, and the next one sets the same mark.
    fn respawn_argv(
        &self,
        name: &str,
        dir: &Path,
        env: &[(String, String)],
        argv: Vec<String>,
        mark: Option<&Mark>,
    ) -> Result<()> {
        let mut args: Vec<String> = Vec::new();
        if let Some(mark) = mark {
            args.extend(["set-option".into(), "-t".into(), target(name)]);
            args.extend([LAUNCHING.into(), mark.to_string(), ";".into()]);
        }
        args.extend(["respawn-pane".into(), "-k".into(), "-t".into()]);
        args.push(target(name));
        args.extend(["-c".into(), dir.to_string_lossy().into_owned()]);
        for (k, v) in env {
            args.extend(["-e".into(), format!("{k}={v}")]);
        }
        args.extend(argv);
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
        let args: Vec<_> = tmux.command().get_args().map(ToOwned::to_owned).collect();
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

    /// A tmux stand-in that fails with `message` its first `failures` calls, then succeeds. The
    /// number of calls it got is in `calls`.
    fn flaky_tmux(failures: u32, message: &str) -> (tempfile::TempDir, Tmux) {
        let dir = tempfile::tempdir().unwrap();
        let body = format!(
            r#"n=$(cat "$0.calls" 2>/dev/null || echo 0); echo $((n+1)) > "$0.calls"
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
        // The two tries, then the mark a launcher may have left is dropped.
        assert_eq!(calls(&dir), 3);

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
                r#"echo "$*" >> "$0.log"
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
                assert_eq!(calls(&dir), 3, "{prefix}: {cause}");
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
}
