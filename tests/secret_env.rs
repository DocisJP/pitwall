//! `secret_env` through the real binary: a stand-in key command prints a dummy, a stand-in agent
//! writes the length of what it got, and the dummy must show nowhere else, for every kind.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::LazyLock;
use std::time::Duration;

use pitwall::kinds::KINDS;
use pitwall::tmux::Tmux;
use serde_json::Value;

/// What the key command prints, unlike any text that another process on this machine may have in
/// its arguments. `KEY` stands for it in the scripts below.
static DUMMY: LazyLock<String> =
    LazyLock::new(|| format!("dummy-{}-not-a-key", std::process::id()));
/// An argument of the key command, which `config` must not show.
const ENTRY: &str = "acme-entry";
const VAR: &str = "ACME_KEY";

const WORKS: &str = "echo KEY";
const FAILS: &str = "echo KEY; echo KEY >&2; exit 3";
const HANGS: &str = "echo KEY; exec sleep 600";
/// From a file, so the stand-in itself puts nothing in an argument list.
const PRINTS_1_MB: &str = "exec cat big";

/// Writes what it got, and its process id, which `exec sleep` keeps.
const AGENT: &str = "echo \"${#ACME_KEY} $$\" >> starts; exec sleep 600";

struct Fixture {
    tmux: Tmux,
    home: common::Home,
    /// The agent the kind's config names.
    agent: &'static str,
}

/// The first agent of `kind` and its table, which runs `command` with `rest` as its other keys.
fn table(kind: &str, dir: &Path, command: &str, rest: &str) -> (&'static str, String) {
    let dir = dir.display();
    let (agent, head) = match kind {
        "claude" => (
            "E1",
            format!(
                "[kind.claude]\nprefix = \"E\"\nconfig_dir = \"{dir}/claude\"\n\
                 busy_mark = \"busy\"\ncommand = '''{command} {{name}}'''"
            ),
        ),
        "antigravity" => (
            "G1",
            format!(
                "[kind.antigravity]\nprefix = \"G\"\ndata_dir = \"{dir}/agy\"\n\
                 command = '''{command} {{model}}'''"
            ),
        ),
        "opencode" => (
            "O1",
            format!(
                "[kind.opencode]\nprefix = \"O\"\ndata_dir = \"{dir}/opencode\"\n\
                 command = '''{command} {{session}}'''"
            ),
        ),
        "codex" => (
            "C1",
            format!(
                "[kind.codex]\nprefix = \"C\"\nhome = \"{dir}\"\nmodel = \"gpt\"\n\
                 command = '''{command} {{model}}'''"
            ),
        ),
        "generic" => (
            "R1",
            format!("[kind.generic.repl]\nprefix = \"R\"\ncommand = '''{command}'''"),
        ),
        other => panic!("give {other} a config here, so its secret_env is known to work"),
    };
    (agent, format!("{head}\ndir = \"{dir}\"\n{rest}\n"))
}

fn fixture(kind: &str, key: &str, command: &str, rest: &str) -> Option<Fixture> {
    if Command::new("tmux").arg("-V").output().is_err() {
        eprintln!("skipped: tmux is not installed");
        return None;
    }
    let home = common::Home::new();
    let dir = home.path();
    fs::write(dir.join("agent"), AGENT).unwrap();
    fs::write(dir.join("big"), DUMMY.repeat(1_000_000 / DUMMY.len())).unwrap();
    let secret = format!(
        "secret_env = {{ {VAR} = [\"sh\", \"{}\", \"{ENTRY}\"] }}\n{rest}",
        dir.join("key").display()
    );
    let (agent, config) = table(kind, dir, command, &secret);
    home.write_config(&config);
    let tmux = home.tmux();
    let f = Fixture { tmux, home, agent };
    f.key(key);
    Some(f)
}

const RUN_AGENT: &str = "exec sh agent";

impl Fixture {
    fn file(&self, name: &str) -> PathBuf {
        self.home.path().join(name)
    }

    /// Replaces what the key command does. It counts its runs.
    fn key(&self, script: &str) {
        let script = script.replace("KEY", &DUMMY);
        let text = format!("echo run >> runs\n{script}\n");
        fs::write(self.file("key"), text).unwrap();
    }

    fn lines(&self, name: &str) -> Vec<String> {
        let text = fs::read_to_string(self.file(name)).unwrap_or_default();
        text.lines().map(str::to_owned).collect()
    }

    /// Runs the binary; whatever it prints may not hold the dummy.
    fn run(&self, args: &[&str]) -> Output {
        let out = self.home.pitwall(args).output().unwrap();
        for text in [&out.stdout, &out.stderr] {
            let text = String::from_utf8_lossy(text);
            assert!(!text.contains(DUMMY.as_str()), "{args:?}: {text}");
        }
        out
    }

    fn ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{args:?}: {err}");
        String::from_utf8(out.stdout).unwrap()
    }

    fn row(&self) -> Value {
        let rows: Value =
            serde_json::from_str(&self.ok(&["status", "--json", self.agent])).unwrap();
        rows[0].clone()
    }

    fn sql(&self, sql: &str) {
        let out = Command::new("sqlite3")
            .arg(self.file("opencode/opencode.db"))
            .arg(format!("\n{sql}"))
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
    }

    /// Gives the agent's session a row whose turn ended, and returns its id.
    fn idle_row(&self) -> String {
        let id = self.tmux.session_option(self.agent, "@pitwall_session");
        let id = id.unwrap().unwrap();
        self.sql(&format!(
            "INSERT INTO session_v2 (id, project_id, directory, title, cost, time_created, \
             time_updated, time_busy, time_idle) VALUES ('{id}', 'p', '/w', 't', 0, 1, 1, 1, 2);"
        ));
        id
    }

    fn screen(&self) -> String {
        // -J joins wrapped lines, so a message can be looked for whole.
        let target = format!("={}:", self.agent);
        self.tmux
            .run(&["capture-pane", "-p", "-J", "-S", "-", "-t", &target])
            .unwrap()
    }

    /// Waits for the agent's `n`th start and checks that it got the whole key, from the key
    /// command's `n`th run, in the process that tmux shows.
    fn started_with_the_key(&self, n: usize) {
        wait_for("the agent to start", || self.lines("starts").len() == n);
        common::wait_for_command(&self.tmux, self.agent, "sleep");
        let pid = self.tmux.pane_format(self.agent, "#{pane_pid}").unwrap();
        let last = self.lines("starts").pop().unwrap();
        assert_eq!(last, format!("{} {pid}", DUMMY.len()));
        assert_eq!(self.lines("runs").len(), n);
        self.nothing_shows_the_key();
    }

    /// Everywhere another process, a person or a log could meet the key.
    fn nothing_shows_the_key(&self) {
        let session = format!("={}", self.agent);
        let tmux = |args: &[&str]| self.tmux.run(args).unwrap();
        let ps = Command::new("ps")
            .args(["-A", "-ww", "-o", "args="])
            .output()
            .unwrap();
        assert!(ps.status.success());
        let start = tmux(&["list-panes", "-a", "-F", "#{pane_start_command}"]);
        assert!(start.contains("launch"), "{start}");
        let shown = [
            ("ps", String::from_utf8_lossy(&ps.stdout).into_owned()),
            ("start command", start),
            (
                "session environment",
                tmux(&["show-environment", "-t", &session]),
            ),
            ("global environment", tmux(&["show-environment", "-g"])),
            (
                "session options",
                tmux(&["show-options", "-t", &format!("{session}:")]),
            ),
            ("global options", tmux(&["show-options", "-g"])),
            ("tmux messages", tmux(&["show-messages"])),
            ("screen", self.screen()),
            ("events", self.ok(&["events", "--json"])),
            ("config", self.ok(&["config"])),
            ("show", self.ok(&["workspace", "show", common::WS])),
            ("status", self.ok(&["status"])),
            ("snapshot", self.ok(&["snapshot", "--json"])),
        ];
        for (place, text) in shown {
            // Only the lines at fault: `ps` lists every process of whoever runs the tests.
            let found: Vec<&str> = text
                .lines()
                .filter(|l| l.contains(DUMMY.as_str()))
                .collect();
            assert!(found.is_empty(), "{place}: {found:?}");
        }
        if let Ok(files) = fs::read_dir(self.home.state_dir()) {
            for path in files.map(|f| f.unwrap().path()).filter(|p| p.is_file()) {
                let text = fs::read_to_string(&path).unwrap();
                assert!(!text.contains(DUMMY.as_str()), "{}: {text}", path.display());
            }
        }
    }
}

fn wait_for(what: &str, mut ok: impl FnMut() -> bool) {
    for _ in 0..200 {
        if ok() {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("timed out waiting for {what}");
}

#[test]
fn the_key_reaches_the_agent_of_every_kind_and_nothing_else() {
    for kind in KINDS {
        let Some(f) = fixture(kind.name, WORKS, RUN_AGENT, "") else {
            return;
        };
        f.ok(&["start", f.agent]);
        f.started_with_the_key(1);

        let config = f.ok(&["config"]);
        let want = format!("{VAR} = [\n    \"sh\",\n    \"***\",\n    \"***\",\n]");
        assert!(config.contains(&want), "{}: {config}", kind.name);
        assert!(!config.contains(ENTRY), "{}: {config}", kind.name);

        // From another terminal: another folder, and nothing of this shell but the home.
        f.ok(&["restart", f.agent]);
        f.started_with_the_key(2);
        let mut other = Command::new(common::BIN);
        other
            .args(["-w", common::WS, "restart", f.agent])
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .envs(f.home.env())
            .current_dir("/");
        let out = other.output().unwrap();
        assert!(out.status.success(), "{out:?}");
        f.started_with_the_key(3);
        f.ok(&["stop", f.agent]);
        f.ok(&["start", f.agent]);
        f.started_with_the_key(4);

        // Its process ends: the pane is dead, as with no launcher, and a start gets a new key.
        let pid = f.tmux.pane_format(f.agent, "#{pane_pid}").unwrap();
        Command::new("kill").arg(pid).status().unwrap();
        wait_for("the dead pane", || f.row()["state"] == "stopped");
        f.ok(&["start", f.agent]);
        f.started_with_the_key(5);
    }
}

#[test]
fn without_its_key_no_agent_starts_and_the_reason_shows_no_output() {
    for kind in KINDS {
        for (key, want) in [
            (FAILS, "sh failed (exit status: 3)"),
            (PRINTS_1_MB, "its first line is over 8192 bytes"),
            ("exit 0", "its first line is empty"),
        ] {
            let Some(f) = fixture(kind.name, key, RUN_AGENT, "") else {
                return;
            };
            f.ok(&["start", f.agent]);
            wait_for("the launcher to give up", || f.row()["state"] == "stopped");
            wait_for("its message", || f.screen().contains(want));
            let screen = f.screen();
            assert!(screen.contains(VAR), "{screen}");
            assert!(screen.contains("was not started"), "{screen}");
            assert!(!screen.contains(ENTRY), "{screen}");
            f.nothing_shows_the_key();
            assert!(f.lines("starts").is_empty(), "the agent ran with no key");

            f.key(WORKS);
            f.ok(&["restart", f.agent]);
            wait_for("the agent", || f.lines("starts").len() == 1);
            assert!(f.lines("starts")[0].starts_with(&format!("{} ", DUMMY.len())));
        }
    }
}

#[test]
fn an_agent_whose_key_command_hangs_is_not_idle_and_gets_no_brief() {
    for kind in KINDS {
        let Some(f) = fixture(kind.name, HANGS, RUN_AGENT, "") else {
            return;
        };
        fs::write(f.file("brief.md"), "# Fix the poll\n").unwrap();
        f.ok(&["start", f.agent]);
        wait_for("the key command", || f.lines("runs").len() == 1);
        let row = f.row();
        assert_eq!(row["state"], "unknown", "{row}");
        let reason = row["reason"].as_str().unwrap();
        assert!(reason.contains("getting its key"), "{row}");
        f.nothing_shows_the_key();
        let brief = f.file("brief.md");
        for args in [
            &["assign", f.agent, brief.to_str().unwrap()][..],
            &["clear", f.agent],
        ] {
            assert!(!f.run(args).status.success(), "{args:?}");
        }
        assert!(f.lines("starts").is_empty());

        // A restart replaces the launcher that waits.
        f.key(WORKS);
        f.ok(&["restart", f.agent]);
        wait_for("the agent", || f.lines("starts").len() == 1);
        common::wait_for_command(&f.tmux, f.agent, "sleep");
        let row = f.row();
        let reason = row["reason"].as_str().unwrap_or_default();
        assert!(!reason.contains("getting its key"), "{row}");
    }
}

/// What the key command left on screen is not the agent's idle mark.
#[test]
fn a_silent_agent_is_not_idle_on_its_key_commands_prompt() {
    let asks = "printf '> \\n' >/dev/tty; echo KEY";
    let Some(f) = fixture("generic", asks, RUN_AGENT, "idle_marks = [\"> \"]") else {
        return;
    };
    f.ok(&["start", "R1"]);
    f.started_with_the_key(1);
    assert_eq!(f.screen().trim(), "");
    assert_eq!(f.row()["state"], "unknown");
}

/// Shows opencode's prompt, which a one-line pane then pushes into its history.
const OPENCODE: &str = "echo \"${#ACME_KEY} $$\" >> starts; echo 'Ask anything…'; exec sleep 600";

/// The state may never be `idle` from before the respawn until the launcher ends, although the
/// last agent's prompt is still in the pane, its row says idle, and so does the new id's.
#[test]
fn an_opencode_agent_without_its_new_key_is_never_proven_idle() {
    for (key, end) in [(HANGS, "unknown"), (FAILS, "stopped")] {
        for verb in ["restart", "clear"] {
            let Some(f) = fixture("opencode", WORKS, RUN_AGENT, "") else {
                return;
            };
            fs::write(f.file("agent"), OPENCODE).unwrap();
            fs::create_dir(f.file("opencode")).unwrap();
            let schema = include_str!("fixtures/opencode/schema.sql");
            f.sql(schema);
            f.ok(&["start", "O1"]);
            wait_for("the prompt", || f.row()["state"] == "idle");
            let old = f.idle_row();
            // Taller first, then short: the prompt goes into the history.
            f.tmux
                .run(&["resize-window", "-t", "=O1:", "-x", "80", "-y", "1"])
                .unwrap();
            f.key(key);

            let states = std::thread::scope(|s| {
                let poll = s.spawn(|| {
                    let mut seen = Vec::new();
                    while f.lines("runs").len() < 2 || seen.len() < 20 {
                        let id = f.tmux.session_option("O1", "@pitwall_session").unwrap();
                        let row = f.row();
                        if id.as_deref() != Some(old.as_str()) {
                            seen.push(row["state"].as_str().unwrap().to_owned());
                        }
                    }
                    seen
                });
                f.ok(&[verb, "O1"]);
                poll.join().unwrap()
            });
            assert!(!states.contains(&"idle".to_owned()), "{verb}: {states:?}");
            assert_ne!(f.idle_row(), old);
            wait_for("the end", || f.row()["state"] == end);
            f.nothing_shows_the_key();
        }
    }
}

/// The real time limit, which `launch`'s unit tests replace with a short one.
#[test]
#[ignore = "takes the launcher's 60 seconds"]
fn a_key_command_that_hangs_is_given_up_on() {
    let Some(f) = fixture("generic", HANGS, RUN_AGENT, "") else {
        return;
    };
    f.ok(&["start", f.agent]);
    std::thread::sleep(Duration::from_secs(55));
    assert_eq!(f.row()["state"], "unknown");
    wait_for("the launcher to give up", || f.row()["state"] == "stopped");
    wait_for("its message", || {
        f.screen().contains("did not finish in time")
    });
    f.nothing_shows_the_key();
    assert!(f.lines("starts").is_empty());
}

/// A prompt that looks like the agent's own idle mark, answered in the pane, then a brief.
#[test]
fn a_key_command_can_ask_in_the_pane_and_its_prompt_is_not_the_agents() {
    let asks = "printf '\\033[?2004h> \\n' >/dev/tty; read -r a; [ \"$a\" = open ] || exit 4; \
                echo KEY";
    let listens = r#"echo "${#ACME_KEY} $$" >> starts; printf '\033[?2004h> \n'; exec awk '{ print > "received"; fflush("received"); print "> "; fflush() }'"#;
    let Some(f) = fixture("generic", asks, listens, "idle_marks = [\"> \"]") else {
        return;
    };
    fs::write(f.file("brief.md"), "# Fix the poll\n").unwrap();
    let brief = f.file("brief.md");
    let assign = ["assign", "R1", brief.to_str().unwrap()];
    f.ok(&["start", "R1"]);
    wait_for("the prompt", || f.screen().contains('>'));
    assert_eq!(f.row()["state"], "unknown");
    let refused = f.run(&assign);
    assert!(!refused.status.success());
    let err = String::from_utf8_lossy(&refused.stderr);
    assert!(err.contains("getting its key"), "{err}");

    f.tmux.type_line("R1", "open").unwrap();
    wait_for("the agent", || f.lines("starts").len() == 1);
    wait_for("its prompt", || f.row()["state"] == "idle");
    f.ok(&assign);
    wait_for("the brief", || {
        f.lines("received")
            .iter()
            .any(|l| l.contains("Fix the poll"))
    });
    f.nothing_shows_the_key();
}

/// The server whose pane shows the panel.
struct Host(Tmux);

impl Drop for Host {
    #[expect(
        clippy::let_underscore_must_use,
        reason = "best-effort cleanup: the server may already be gone"
    )]
    fn drop(&mut self) {
        let _ = self.0.run(&["kill-server"]);
    }
}

#[test]
fn the_panel_restarts_an_agent_with_its_key() {
    let Some(f) = fixture("generic", WORKS, RUN_AGENT, "") else {
        return;
    };
    f.ok(&["start", "R1"]);
    f.started_with_the_key(1);
    let host = Host(Tmux::new(&f.file("host").to_string_lossy()).unwrap());
    let mut panel: Vec<String> = ["new-session", "-d", "-x", "100", "-y", "30", "-s", "host"]
        .map(String::from)
        .into();
    panel.extend(f.home.pitwall_argv(common::BIN, &["TMUX"], &[]));
    host.0.run(&panel).unwrap();
    let screen = || host.0.run(&["capture-pane", "-p", "-t", "=host:"]).unwrap();
    let press = |key: &str| host.0.run(&["send-keys", "-t", "=host:", key]).unwrap();
    wait_for("the panel to list R1", || screen().contains("R1"));
    press("r");
    wait_for("the question", || screen().contains("restart R1?"));
    press("y");
    f.started_with_the_key(2);
    assert!(!screen().contains(DUMMY.as_str()), "{}", screen());
}

#[test]
fn a_config_without_secret_env_starts_with_no_launcher() {
    for kind in KINDS {
        let Some(f) = fixture(kind.name, WORKS, RUN_AGENT, "") else {
            return;
        };
        let (_, config) = table(kind.name, f.home.path(), RUN_AGENT, "");
        f.home.write_config(&config);
        f.ok(&["start", f.agent]);
        wait_for("the agent", || f.lines("starts").len() == 1);
        assert!(f.lines("starts")[0].starts_with("0 "));
        assert!(f.lines("runs").is_empty());
        let start = f
            .tmux
            .pane_format(f.agent, "#{pane_start_command}")
            .unwrap();
        let start = start.trim_matches('"');
        assert!(start.starts_with(RUN_AGENT), "{}: {start}", kind.name);
    }
}

#[test]
fn launch_outside_an_agents_pane_is_refused() {
    let Some(f) = fixture("generic", WORKS, RUN_AGENT, "") else {
        return;
    };
    let out = f.run(&["launch", "R1", "--", "true"]);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success() && err.contains("tmux pane"), "{err}");
    assert!(f.lines("runs").is_empty());
}
