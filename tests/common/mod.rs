//! A hermetic home for tests that run the real binary: a temp dir as `HOME`, `XDG_CONFIG_HOME`,
//! `XDG_STATE_HOME` and `TMUX_TMPDIR`, holding one workspace, so its derived socket
//! `pitwall-<name>` lives in the temp dir and never meets the user's servers or config.

#![allow(dead_code, reason = "each test crate uses its own part of this module")]

use std::fs;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::Command;

use pitwall::tmux::Tmux;

/// The one workspace every test runs in, passed as `-w`.
pub const WS: &str = "t";

pub const BIN: &str = env!("CARGO_BIN_EXE_pitwall");

/// Variables from before workspaces: the binary refuses to run while any is set, so a developer
/// shell that still has one must not leak it into a test.
const LEGACY: [&str; 4] = [
    "PITWALL_CONFIG",
    "PITWALL_STATE_DIR",
    "AG_CONFIG",
    "AG_STATE_DIR",
];

/// The variables tmux reads to decide whether a client is UTF-8. Every run of the binary drops
/// them, so the whole suite reaches tmux as a C-locale host does (a container, a cron job, an
/// ssh session without `LANG`): the case where tmux rewrites what it prints.
pub const LOCALE: [&str; 3] = ["LANG", "LC_ALL", "LC_CTYPE"];

pub struct Home {
    dir: tempfile::TempDir,
    /// `dir` as tmux sees it: it resolves `TMUX_TMPDIR` to its real path (on macOS `/var` is
    /// `/private/var`), so the socket path must be built from the same one.
    root: PathBuf,
}

impl Drop for Home {
    #[expect(
        clippy::let_underscore_must_use,
        reason = "best-effort cleanup: the server may already be gone"
    )]
    fn drop(&mut self) {
        let _ = self.tmux().run(&["kill-server"]);
    }
}

impl Home {
    pub fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::create_dir_all(root.join("home")).unwrap();
        Self { dir, root }
    }

    /// A folder for the test's own files (briefs, fixtures, agent dirs).
    pub fn path(&self) -> &Path {
        &self.root
    }

    /// Writes the workspace's config where the binary derives it from the name.
    pub fn write_config(&self, toml: &str) {
        let path = self.config_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, toml).unwrap();
    }

    pub fn config_path(&self) -> PathBuf {
        self.root
            .join("config/pitwall/workspaces")
            .join(format!("{WS}.toml"))
    }

    pub fn state_dir(&self) -> PathBuf {
        self.root.join("state/pitwall").join(WS)
    }

    /// The workspace's server, reached by the path that `-L pitwall-<name>` derives under
    /// `TMUX_TMPDIR`. Nothing is started.
    pub fn tmux(&self) -> Tmux {
        let uid = fs::metadata(&self.root).unwrap().uid();
        let dir = self.root.join(format!("tmux-{uid}"));
        // `-L` refuses a socket folder others can read; `-S` does not create it.
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .unwrap();
        Tmux::new(&dir.join(format!("pitwall-{WS}")).to_string_lossy()).unwrap()
    }

    /// Gives the running server this home as its environment, as a server started by `pitwall`
    /// from such a shell has, so the panes it spawns from now on (a view's `follow`, a `#()`
    /// title) run the binary with `-L` and find this same server.
    pub fn share_env(&self, tmux: &Tmux) {
        let env = self.env();
        let mut args = Vec::new();
        for (k, v) in &env {
            args.extend(["set-environment", "-g", k, v, ";"]);
        }
        for k in LEGACY {
            args.extend(["set-environment", "-gu", k, ";"]);
        }
        args.pop();
        tmux.run(&args).unwrap();
    }

    pub fn env(&self) -> Vec<(String, String)> {
        let p = |s: &str| self.root.join(s).to_string_lossy().into_owned();
        vec![
            ("HOME".into(), p("home")),
            ("XDG_CONFIG_HOME".into(), p("config")),
            ("XDG_STATE_HOME".into(), p("state")),
            ("TMUX_TMPDIR".into(), p("")),
        ]
    }

    /// `pitwall -w <WS> <args>` in this home, outside tmux.
    pub fn pitwall(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(BIN);
        cmd.args(["-w", WS]).args(args).envs(self.env());
        for k in LEGACY.iter().chain(&LOCALE) {
            cmd.env_remove(k);
        }
        cmd.env_remove("TMUX");
        cmd
    }

    /// `env -u <unset>… K=V… <extra>… <bin> -w <WS>` as an argv, for a binary that a tmux pane
    /// runs.
    pub fn pitwall_argv(&self, bin: &str, unset: &[&str], extra: &[&str]) -> Vec<String> {
        let mut argv = vec!["env".to_string()];
        for k in unset.iter().chain(&LEGACY).chain(&LOCALE) {
            argv.extend(["-u".into(), k.to_string()]);
        }
        argv.extend(self.env().into_iter().map(|(k, v)| format!("{k}={v}")));
        argv.extend(extra.iter().map(|e| e.to_string()));
        argv.extend([bin.into(), "-w".into(), WS.into()]);
        argv
    }

    /// Writes the Claude Code session file for `name`'s pane under `<home>/claude`, with
    /// `status` (`idle` or `busy`), so a stand-in reads as a Claude agent from its files: the
    /// proof `assign` and `clear` ask for before typing.
    pub fn claude_session(&self, tmux: &Tmux, name: &str, status: &str) {
        let pid = tmux
            .list_panes()
            .unwrap()
            .into_iter()
            .find(|p| p.session == name)
            .unwrap()
            .pid;
        let sessions = self.root.join("claude/sessions");
        fs::create_dir_all(&sessions).unwrap();
        let file = serde_json::json!({
            "pid": pid,
            "sessionId": "00000000-0000-4000-8000-000000000001",
            "cwd": self.root.to_string_lossy(),
            "status": status,
        });
        fs::write(sessions.join(format!("{pid}.json")), file.to_string()).unwrap();
    }

    /// The same as one shell line, for a binary typed into a pane.
    pub fn pitwall_line(&self, args: &[&str]) -> String {
        self.pitwall_argv(BIN, &[], &[])
            .iter()
            .map(String::as_str)
            .chain(args.iter().copied())
            .map(pitwall::views::shell_quote)
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// Waits until the active pane of `name` runs `command`. A new pane needs a moment before its
/// folder and screen are its own: on Linux, tmux 3.6 asks systemd for a cgroup in the child
/// before its `chdir`, and until then `#{pane_current_path}` is the server's folder. The exec
/// of `command` comes after the `chdir`, so once it shows, both are settled.
pub fn wait_for_command(tmux: &Tmux, name: &str, command: &str) {
    let target = format!("={name}:");
    let mut last = String::new();
    for _ in 0..100 {
        last = tmux
            .run(&[
                "display-message",
                "-p",
                "-t",
                &target,
                "#{pane_current_command}",
            ])
            .unwrap_or_default();
        if last.trim() == command {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    panic!("{name} never ran {command}: it runs {:?}", last.trim());
}
