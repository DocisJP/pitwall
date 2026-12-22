//! `secret_env` through the real binary: a stand-in key command prints a dummy, a stand-in agent
//! writes the length of what it got, and the dummy must show nowhere else, for every kind.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::LazyLock;
use std::time::Duration;

use pitwall::config::Config;
use pitwall::kinds::{Ctx, KINDS, StartArgs};
use pitwall::labels::Labels;
use pitwall::service::{self, Verb};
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

    fn config(&self) -> String {
        self.home.config_path().display().to_string()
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
        self.started_with_the_key_after(n, n);
    }

    fn started_with_the_key_after(&self, n: usize, runs: usize) {
        wait_for("the agent to start", || self.lines("starts").len() == n);
        common::wait_for_command(&self.tmux, self.agent, "sleep");
        let pid = self.tmux.pane_format(self.agent, "#{pane_pid}").unwrap();
        let last = self.lines("starts").pop().unwrap();
        assert_eq!(last, format!("{} {pid}", DUMMY.len()));
        assert_eq!(self.lines("runs").len(), runs);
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

/// Codex's title and its empty input box, as 0.179.0 draws them in an 80 by 24 pane: all that
/// proves a Codex idle.
fn codex_prompt() -> String {
    let rule = "─".repeat(80);
    format!(
        "\x1b]2;Ready | 01a00000-1111-7222-8333-44444... | gpt\x07\x1b[19;1H{rule}\
         \x1b[20;1H› Ask Codex to do anything\x1b[21;1H{rule}\x1b[20;3H"
    )
}

/// Draws that prompt, then does what [`AGENT`] does.
const CODEX: &str = "cat prompt; echo \"${#ACME_KEY} $$\" >> starts; exec sleep 600";

fn codex(key: &str) -> Option<Fixture> {
    let f = fixture("codex", key, RUN_AGENT, "")?;
    fs::write(f.file("prompt"), codex_prompt()).unwrap();
    fs::write(f.file("agent"), CODEX).unwrap();
    Some(f)
}

/// The key command draws the whole idle screen itself, title and cursor included: the worst that
/// the last agent could have left in the pane.
#[test]
fn a_codex_agent_is_not_idle_on_an_old_title_and_prompt() {
    let Some(f) = codex("cat prompt >/dev/tty; until [ -e go ]; do sleep 0.05; done; echo KEY")
    else {
        return;
    };
    fs::write(f.file("brief.md"), "# Fix the poll\n").unwrap();
    let brief = f.file("brief.md");
    // Silent once it has its key, so all that could look idle is what was there before.
    fs::write(f.file("agent"), AGENT).unwrap();
    f.ok(&["start", "C1"]);
    let title = || f.tmux.pane_format("C1", "#{pane_title}").unwrap();
    wait_for("the prompt", || f.screen().contains("Ask Codex"));
    assert!(title().starts_with("Ready | "), "{}", title());
    assert!(f.is_getting_its_key(), "{}", f.row());
    for args in [
        &["assign", "C1", brief.to_str().unwrap()][..],
        &["clear", "C1"],
    ] {
        let out = f.run(args);
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{args:?}");
        assert!(err.contains("getting its key"), "{args:?}: {err}");
    }
    // The same screen with no mark is an idle Codex, so it is the mark that decides.
    let mark = f.mark().unwrap();
    f.tmux
        .run(&["set-option", "-u", "-t", "=C1:", MARK])
        .unwrap();
    assert_eq!(f.row()["state"], "idle");
    f.tmux.set_session_option("C1", MARK, &mark).unwrap();

    fs::write(f.file("go"), "").unwrap();
    f.started_with_the_key(1);
    assert_eq!((title().as_str(), f.screen().trim()), ("", ""));
    assert_eq!(f.row()["state"], "unknown", "{}", f.row());
}

/// From the old Codex to the end of the new one's launcher, however the restart is made.
#[test]
fn a_codex_restart_is_never_idle_before_the_new_one_runs() {
    for (key, end) in [(HANGS, "unknown"), (FAILS, "stopped")] {
        for by_hand in [false, true] {
            let Some(f) = codex(WORKS) else { return };
            f.ok(&["start", "C1"]);
            f.started_with_the_key(1);
            wait_for("the prompt", || f.row()["state"] == "idle");
            let old = f.tmux.pane_format("C1", "#{pane_pid}").unwrap();
            f.key(key);
            let states = std::thread::scope(|s| {
                let poll = s.spawn(|| {
                    let mut seen = Vec::new();
                    while f.lines("runs").len() < 2 || seen.len() < 20 {
                        let pid = f.tmux.pane_format("C1", "#{pane_pid}").unwrap();
                        let row = f.row();
                        if pid != old {
                            seen.push(row["state"].as_str().unwrap().to_owned());
                        }
                    }
                    seen
                });
                if by_hand {
                    f.tmux.run(&["respawn-pane", "-k", "-t", "=C1:"]).unwrap();
                } else {
                    f.ok(&["restart", "C1"]);
                }
                poll.join().unwrap()
            });
            assert!(
                !states.contains(&"idle".to_owned()),
                "{by_hand}: {states:?}"
            );
            wait_for("the end", || f.row()["state"] == end);
            assert_eq!(f.lines("runs").len(), 2, "one key command for each start");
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

impl Host {
    /// The panel, once it lists R1.
    fn panel(f: &Fixture) -> Self {
        let host = Self(Tmux::new(&f.file("host").to_string_lossy()).unwrap());
        let mut panel: Vec<String> = ["new-session", "-d", "-x", "160", "-y", "30", "-s", "host"]
            .map(String::from)
            .into();
        panel.extend(f.home.pitwall_argv(common::BIN, &["TMUX"], &[]));
        host.0.run(&panel).unwrap();
        wait_for("the panel to list R1", || host.screen().contains("R1"));
        host
    }

    fn screen(&self) -> String {
        self.0.run(&["capture-pane", "-p", "-t", "=host:"]).unwrap()
    }

    fn press(&self, key: &str) {
        self.0.run(&["send-keys", "-t", "=host:", key]).unwrap();
    }

    fn restart_r1(&self) {
        self.press("r");
        wait_for("the question", || self.screen().contains("restart R1?"));
        self.press("y");
    }
}

#[test]
fn the_panel_restarts_an_agent_with_its_key() {
    let Some(f) = fixture("generic", WORKS, RUN_AGENT, "") else {
        return;
    };
    f.ok(&["start", "R1"]);
    f.started_with_the_key(1);
    let host = Host::panel(&f);
    host.restart_r1();
    f.started_with_the_key(2);
    assert!(!host.screen().contains(DUMMY.as_str()), "{}", host.screen());
}

/// The panel read its config before the `secret_env` was there.
#[test]
fn an_open_panel_gives_a_key_that_was_added_since() {
    let Some(f) = fixture("generic", WORKS, RUN_AGENT, "") else {
        return;
    };
    let with_key = fs::read_to_string(f.home.config_path()).unwrap();
    f.home
        .write_config(&table("generic", f.home.path(), RUN_AGENT, "").1);
    f.ok(&["start", "R1"]);
    wait_for("the agent", || f.lines("starts").len() == 1);
    let host = Host::panel(&f);
    let pid = f.tmux.pane_format("R1", "#{pane_pid}").unwrap();

    f.home.write_config("[kind.generic.repl\n");
    host.restart_r1();
    wait_for("the refusal", || {
        host.screen().contains("nothing was started or changed")
    });
    assert_eq!(f.tmux.pane_format("R1", "#{pane_pid}").unwrap(), pid);

    f.home.write_config(&with_key);
    host.restart_r1();
    wait_for("the restart", || f.lines("starts").len() == 2);
    let last = f.lines("starts").pop().unwrap();
    assert!(last.starts_with(&format!("{} ", DUMMY.len())), "{last}");
}

/// What the panel, `up`, `restart` and `assign --issue` call, on a config read before the key moved
/// from `env` to `secret_env`. The launcher itself does not run here: this binary stands for it.
#[test]
fn every_start_reads_the_config_again() {
    for kind in KINDS {
        let Some(f) = fixture(kind.name, WORKS, RUN_AGENT, "") else {
            return;
        };
        let with_key = fs::read_to_string(f.home.config_path()).unwrap();
        let old = format!("env = {{ {VAR} = \"{}\" }}", *DUMMY);
        f.home
            .write_config(&table(kind.name, f.home.path(), RUN_AGENT, &old).1);
        let ctx = Ctx::new(
            Config::load_from(&f.home.config_path()).unwrap(),
            f.tmux.clone().owned_by(common::WS),
            Labels::default(),
        )
        .read_from(&f.home.config_path());
        let start = || {
            let started = service::start(&ctx, &[f.agent.to_owned()], &StartArgs::default());
            started.unwrap().remove(0).1
        };
        let restart = || service::act(&ctx, Verb::Restart, f.agent);
        let format = |what: &str| f.tmux.pane_format(f.agent, what).unwrap();
        let shown = || {
            let env = f.tmux.run(&["show-environment", "-t", f.agent]).unwrap();
            format("#{pane_start_command}") + &env
        };

        f.home.write_config("[kind");
        assert!(start().is_err(), "{}", kind.name);
        assert!(!f.tmux.has_session(f.agent).unwrap(), "{}", kind.name);

        f.home.write_config(&with_key);
        assert!(start().unwrap());
        assert!(shown().contains(" launch "), "{}: {}", kind.name, shown());
        assert!(!shown().contains(DUMMY.as_str()), "{}", kind.name);

        // With no key there is no launcher, and then there is one again.
        f.home
            .write_config(&table(kind.name, f.home.path(), RUN_AGENT, "").1);
        restart().unwrap();
        assert!(!shown().contains(" launch "), "{}: {}", kind.name, shown());
        let pid = format("#{pane_pid}");
        f.home.write_config("[kind");
        let e = format!("{:#}", restart().unwrap_err());
        assert!(e.contains("nothing was started or changed"), "{e}");
        assert_eq!(format("#{pane_pid}"), pid, "{}", kind.name);
        f.home.write_config(&with_key);
        restart().unwrap();
        assert!(shown().contains(" launch "), "{}: {}", kind.name, shown());
    }
}

const MARK: &str = "@pitwall_launching";

impl Fixture {
    fn mark(&self) -> Option<String> {
        self.tmux.session_option(self.agent, MARK).unwrap()
    }

    fn is_getting_its_key(&self) -> bool {
        let row = self.row();
        let reason = row["reason"].as_str().unwrap_or_default();
        row["state"] == "unknown" && reason.contains("getting its key")
    }
}

/// A key command that ends once the test writes the file `go`.
const WAITS: &str = "until [ -e go ]; do sleep 0.05; done; echo KEY";

/// A second restart marks the pane, and before it replaces the first one's launcher, that one gets
/// its key.
#[test]
fn a_launcher_leaves_the_mark_of_a_newer_start() {
    let Some(f) = fixture("generic", WAITS, RUN_AGENT, "") else {
        return;
    };
    f.ok(&["start", "R1"]);
    wait_for("the key command", || f.lines("runs").len() == 1);
    f.tmux.set_session_option("R1", MARK, "1-1").unwrap();
    fs::write(f.file("go"), "").unwrap();
    wait_for("the launcher to end", || f.row()["state"] == "stopped");
    assert_eq!(f.mark().as_deref(), Some("1-1"));
    assert!(f.screen().contains("another start"), "{}", f.screen());
    assert!(f.lines("starts").is_empty());

    f.ok(&["restart", "R1"]);
    f.started_with_the_key_after(1, 2);
    assert_eq!(f.mark(), None);

    // The mark is there already when the older launcher comes in.
    f.tmux.set_session_option("R1", MARK, "2-2").unwrap();
    f.tmux.run(&["respawn-pane", "-k", "-t", "=R1:"]).unwrap();
    wait_for("the launcher to end", || f.row()["state"] == "stopped");
    assert_eq!(f.mark().as_deref(), Some("2-2"));
    assert_eq!(f.lines("starts").len(), 1);
}

/// The mark is there while the old agent still runs, whose prompt would pass for the new one's.
#[test]
fn a_restart_marks_the_pane_before_it_ends_the_old_agent() {
    let Some(f) = fixture("generic", WORKS, RUN_AGENT, "") else {
        return;
    };
    f.ok(&["start", "R1"]);
    f.started_with_the_key(1);
    let old = f.tmux.pane_format("R1", "#{pane_pid}").unwrap();
    let record = format!("set-option -gaF @seen '#{{pane_pid}}:#{{{MARK}}} '");
    f.tmux
        .run(&["set-hook", "-g", "after-set-option", &record])
        .unwrap();
    f.ok(&["restart", "R1"]);
    f.started_with_the_key(2);
    let seen = f.tmux.global_option("@seen").unwrap().unwrap();
    let marked = |s: &str| {
        s.strip_prefix(&format!("{old}:"))
            .is_some_and(|m| !m.is_empty())
    };
    assert!(seen.split(' ').any(marked), "{old} in {seen}");
}

/// Without the check in the same step, the older launcher would empty the newer process's screen and
/// start an agent outside the pane. It ignores the hangup, so it outlives its pane.
#[test]
fn a_launcher_whose_pane_was_taken_leaves_it_alone() {
    let Some(f) = fixture("generic", WAITS, RUN_AGENT, "") else {
        return;
    };
    f.ok(&["start", "R1"]);
    wait_for("the key command", || f.lines("runs").len() == 1);
    let respawn = |command: &str| {
        let args = ["respawn-pane", "-k", "-t", "=R1:", command];
        f.tmux.run(&args).unwrap();
    };
    let mark = f.mark().unwrap();
    let config = f.config();
    let launch = [
        "launch", "R1", "--config", &config, "--mark", &mark, "--", RUN_AGENT,
    ];
    let launch = f.home.pitwall_line(&launch);
    respawn(&format!("trap '' HUP; exec {launch}"));
    wait_for("its key command", || f.lines("runs").len() == 2);
    let launcher = f.tmux.pane_format("R1", "#{pane_pid}").unwrap();
    let runs = || {
        let ps = Command::new("ps").args(["-p", &launcher]).output();
        ps.unwrap().status.success()
    };
    respawn("echo newer; exec sleep 600");
    wait_for("the newer process", || f.screen().contains("newer"));
    assert!(runs(), "the launcher had to outlive its pane");
    assert_eq!(f.mark().as_ref(), Some(&mark), "only the process differs");
    fs::write(f.file("go"), "").unwrap();
    wait_for("the launcher to end", || {
        !runs() || !f.lines("starts").is_empty()
    });
    assert!(f.lines("starts").is_empty(), "an agent runs with no pane");
    assert!(f.screen().contains("newer"), "{}", f.screen());
    assert_eq!(f.mark(), Some(mark));
}

/// The last restart to reach tmux must have its launcher and its mark.
#[test]
fn restarts_at_once_leave_the_agent_running() {
    for kind in ["generic", "codex"] {
        let Some(f) = fixture(kind, WORKS, RUN_AGENT, "") else {
            return;
        };
        f.ok(&["start", f.agent]);
        f.started_with_the_key(1);
        for round in 0..8 {
            std::thread::scope(|s| {
                for _ in 0..3 {
                    s.spawn(|| f.ok(&["restart", f.agent]));
                }
            });
            wait_for("the launchers to end", || !f.is_getting_its_key());
            assert_ne!(f.row()["state"], "stopped", "{round}: {}", f.screen());
            common::wait_for_command(&f.tmux, f.agent, "sleep");
            assert_eq!(f.mark(), None);
        }
    }
}

/// Started for an agent with a key, and then the config says nothing of one.
#[test]
fn the_launcher_starts_no_agent_without_a_secret_env() {
    let Some(f) = fixture("generic", WORKS, RUN_AGENT, "") else {
        return;
    };
    f.ok(&["start", "R1"]);
    f.started_with_the_key(1);
    f.home
        .write_config(&table("generic", f.home.path(), RUN_AGENT, "").1);
    f.tmux.run(&["respawn-pane", "-k", "-t", "=R1:"]).unwrap();
    wait_for("the refusal", || {
        f.screen().contains("no secret_env for it")
    });
    wait_for("the launcher to end", || f.row()["state"] == "stopped");
    assert_eq!((f.lines("starts").len(), f.lines("runs").len()), (1, 1));
}

/// The same agent name on another workspace's server would get this one's key.
#[test]
fn launch_on_another_workspaces_server_runs_no_key_command() {
    let Some(f) = fixture("generic", WORKS, RUN_AGENT, "") else {
        return;
    };
    f.ok(&["start", "R1"]);
    f.started_with_the_key(1);
    let tag = "@pitwall_workspace";
    f.tmux.set_global_option(tag, "other").unwrap();
    f.tmux.run(&["respawn-pane", "-k", "-t", "=R1:"]).unwrap();
    wait_for("the refusal", || {
        f.screen().contains("belongs to workspace other")
    });
    assert_eq!((f.lines("starts").len(), f.lines("runs").len()), (1, 1));
    assert_eq!(f.mark(), None);
}

#[test]
fn a_respawn_by_hand_is_marked_too() {
    let Some(f) = fixture("generic", WORKS, RUN_AGENT, "") else {
        return;
    };
    f.ok(&["start", "R1"]);
    f.started_with_the_key(1);
    assert_eq!(f.mark(), None);
    f.key(WAITS);
    f.tmux.run(&["respawn-pane", "-k", "-t", "=R1:"]).unwrap();
    wait_for("the key command", || f.lines("runs").len() == 2);
    assert!(f.is_getting_its_key(), "{}", f.row());
    fs::write(f.file("go"), "").unwrap();
    f.started_with_the_key(2);
    assert_eq!(f.mark(), None);
}

#[test]
fn a_restart_with_no_secret_env_drops_the_mark_of_a_failed_launcher() {
    let Some(f) = fixture("generic", FAILS, RUN_AGENT, "") else {
        return;
    };
    f.ok(&["start", "R1"]);
    wait_for("the launcher to give up", || f.row()["state"] == "stopped");
    assert!(f.mark().is_some());
    f.home
        .write_config(&table("generic", f.home.path(), RUN_AGENT, "").1);
    f.ok(&["restart", "R1"]);
    assert_eq!(f.mark(), None);
    assert!(!f.is_getting_its_key(), "{}", f.row());
}

/// `launch R1` as the first process of another pane, and typed into a shell, on the agent's server
/// and on another one that has an R1 too.
#[test]
fn launch_in_a_pane_that_is_not_the_agents_touches_nothing() {
    let asks = format!("echo asking >/dev/tty; {WAITS}");
    let Some(f) = fixture("generic", &asks, RUN_AGENT, "") else {
        return;
    };
    f.ok(&["start", "R1"]);
    wait_for("the prompt", || f.screen().contains("asking"));
    let mark = f.mark();
    let launch = f.home.pitwall_line(&[
        "launch",
        "R1",
        "--config",
        &f.config(),
        "--mark",
        "1-1",
        "--",
        "true",
    ]);
    let typed = format!("echo before; {launch} 2>&1; echo after; exec sleep 600");
    let other = Host(Tmux::new(&f.file("other").to_string_lossy()).unwrap());
    let refused = "only as the process of R1's own tmux pane";
    let shown = |tmux: &Tmux, name: &str| {
        let target = format!("={name}:");
        tmux.run(&["capture-pane", "-p", "-J", "-S", "-", "-t", &target])
            .unwrap()
    };
    for (tmux, name, command) in [
        (&f.tmux, "notes", &format!("exec {launch}")),
        (&f.tmux, "shell", &typed),
        (&other.0, "R1", &typed),
    ] {
        tmux.new_session(name, f.home.path(), &[], command).unwrap();
        wait_for("the refusal", || shown(tmux, name).contains(refused));
    }
    wait_for("the other R1", || shown(&other.0, "R1").contains("after"));
    assert!(shown(&other.0, "R1").contains("before"));
    assert_eq!(f.lines("runs").len(), 1, "no key command ran");
    assert!(f.screen().contains("asking"), "{}", f.screen());
    assert_eq!(f.mark(), mark);
    assert!(f.is_getting_its_key(), "{}", f.row());
}

#[test]
fn launch_takes_only_an_agents_name() {
    let Some(f) = fixture("generic", WORKS, RUN_AGENT, "") else {
        return;
    };
    for name in [
        "R",
        "R1:",
        "=R1",
        "R1 ; kill-server",
        "#{pid}",
        "../R1",
        "X1",
    ] {
        let out = f.run(&[
            "launch",
            name,
            "--config",
            &f.config(),
            "--mark",
            "1-1",
            "--",
            "true",
        ]);
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains("is not an agent name"), "{name}: {err}");
        assert!(!out.status.success());
    }
    assert!(f.lines("runs").is_empty());
}

/// The placeholder's name is no exception, and a kind has another way to open a pane first.
#[test]
fn only_a_held_session_has_no_launcher() {
    let Some(f) = fixture("generic", WORKS, "cat", "") else {
        return;
    };
    f.ok(&["start", "R1"]);
    common::wait_for_command(&f.tmux, "R1", "cat");
    assert_eq!(f.lines("runs").len(), 1);

    let ctx = Ctx::new(
        Config::load_from(&f.home.config_path()).unwrap(),
        f.tmux.clone().owned_by(common::WS),
        Labels::default(),
    );
    ctx.tmux.hold_session("R2", f.home.path(), &[]).unwrap();
    common::wait_for_command(&f.tmux, "R2", "cat");
    let start = f.tmux.pane_format("R2", "#{pane_start_command}").unwrap();
    assert!(!start.contains("launch"), "{start}");
    assert_eq!(f.tmux.session_option("R2", MARK).unwrap(), None);
}

/// What the README states: a key that was in `env` stays in the session's environment until a stop,
/// the key command's `PATH` is that of the shell that asked for the start or the restart, and
/// `SSH_AUTH_SOCK` and `DISPLAY` those of the start.
#[test]
fn what_tmux_keeps_and_replaces_in_the_environment() {
    let Some(f) = fixture(
        "generic",
        "echo \"$PATH\" >> paths; echo \"$SSH_AUTH_SOCK $DISPLAY\" >> shells; echo KEY",
        RUN_AGENT,
        "",
    ) else {
        return;
    };
    let with_key = fs::read_to_string(f.home.config_path()).unwrap();
    let old = format!("env = {{ {VAR} = \"old-dummy\" }}");
    f.home
        .write_config(&table("generic", f.home.path(), RUN_AGENT, &old).1);
    f.ok(&["start", "R1"]);
    wait_for("the agent", || f.lines("starts").len() == 1);
    f.home.write_config(&with_key);
    let kept = || {
        let env = f.tmux.run(&["show-environment", "-t", "=R1"]).unwrap();
        env.contains("old-dummy")
    };
    let path = format!("{}:/nowhere/acme", std::env::var("PATH").unwrap());
    let restart = f
        .home
        .pitwall(&["restart", "R1"])
        .env("PATH", &path)
        .output();
    assert!(restart.unwrap().status.success());
    wait_for("the restart", || f.lines("starts").len() == 2);
    assert_eq!(f.lines("paths"), [path]);
    assert!(kept());
    // Another session keeps the server, whose own environment is not the next shell's.
    f.tmux
        .new_session("notes", f.home.path(), &[], "exec sleep 600")
        .unwrap();
    f.ok(&["stop", "R1"]);
    for (n, verb) in [(3, "start"), (4, "restart")] {
        let mut from_shell = f.home.pitwall(&[verb, "R1"]);
        from_shell
            .env("SSH_AUTH_SOCK", format!("/nowhere/{verb}"))
            .env("DISPLAY", format!(":{verb}"));
        assert!(from_shell.output().unwrap().status.success());
        wait_for(verb, || f.lines("starts").len() == n);
        assert_eq!(f.lines("shells").pop().unwrap(), "/nowhere/start :start");
    }
    assert!(!kept());
}

/// What the README states: the key command has the kind's `env`, but for its `PATH`.
#[test]
fn the_key_command_sees_the_kinds_env() {
    let Some(f) = fixture(
        "generic",
        "echo \"$HOME $ACME_PROFILE $PATH\" >> seen; echo KEY",
        RUN_AGENT,
        "env = { HOME = \"/nowhere\", ACME_PROFILE = \"work\", PATH = \"/nowhere/bin\" }",
    ) else {
        return;
    };
    let path = std::env::var("PATH").unwrap();
    for (n, verb) in [(1, "start"), (2, "restart")] {
        f.ok(&[verb, "R1"]);
        f.started_with_the_key(n);
        assert_eq!(
            f.lines("seen").pop().unwrap(),
            format!("/nowhere work {path}")
        );
    }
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

/// An agent with a config home of its own, for tools that have no setting for it. The launcher runs
/// with that `env` too, and must still find pitwall's config.
#[test]
fn the_agents_env_does_not_change_where_the_launcher_looks() {
    for kind in KINDS {
        let env = "env = { XDG_CONFIG_HOME = \"/nowhere/cfg\", HOME = \"/nowhere\" }";
        let Some(f) = fixture(kind.name, WORKS, RUN_AGENT, env) else {
            return;
        };
        f.ok(&["start", f.agent]);
        f.started_with_the_key(1);
        f.ok(&["restart", f.agent]);
        f.started_with_the_key(2);
    }
}

#[test]
fn launch_outside_an_agents_pane_is_refused() {
    let Some(f) = fixture("generic", WORKS, RUN_AGENT, "") else {
        return;
    };
    let out = f.run(&[
        "launch",
        "R1",
        "--config",
        &f.config(),
        "--mark",
        "1-1",
        "--",
        "true",
    ]);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success() && err.contains("tmux pane"), "{err}");
    assert!(f.lines("runs").is_empty());
}
