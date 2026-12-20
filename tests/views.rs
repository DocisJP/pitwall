//! The split view and pane titles on a private tmux server, through the real `pitwall` binary with
//! its config pointed at that server.

mod common;

use std::path::Path;
use std::process::Command;

use common::{BIN, WS};
use pitwall::palette::Selection;
use pitwall::tmux::Tmux;
use pitwall::views::{self, Child, VIEW};

struct Fixture {
    tmux: Tmux,
    home: common::Home,
}

fn fixture(agents: &[&str]) -> Option<Fixture> {
    if Command::new("tmux").arg("-V").output().is_err() {
        eprintln!("skipped: tmux is not installed");
        return None;
    }
    let home = common::Home::new();
    let p = |s: &str| home.path().join(s).to_string_lossy().into_owned();
    std::fs::create_dir_all(home.path().join("claude/sessions")).unwrap();
    home.write_config(&format!(
        r#"
[kind.claude]
prefix = "E"
dir = "{dir}"
config_dir = "{claude}"
command = "claude -n {{name}}"
busy_mark = "esc to interrupt"

[kind.antigravity]
prefix = "G"
dir = "{dir}"
data_dir = "{agy}"
"#,
        dir = p(""),
        claude = p("claude"),
        agy = p("agy"),
    ));
    let tmux = home.tmux();
    for name in agents {
        tmux.new_session(name, home.path(), &[], "sleep 600")
            .unwrap();
    }
    if !agents.is_empty() {
        home.share_env(&tmux);
    }
    Some(Fixture { tmux, home })
}

impl Fixture {
    fn pitwall(&self, args: &[&str]) -> std::process::Output {
        self.pitwall_with(args, &[])
    }

    fn pitwall_with(&self, args: &[&str], env: &[(&str, &str)]) -> std::process::Output {
        self.home
            .pitwall(args)
            .envs(env.iter().copied())
            .env_remove("NO_COLOR")
            .output()
            .unwrap()
    }

    fn view_panes(&self) -> Vec<String> {
        self.tmux
            .run(&[
                "list-panes",
                "-t",
                &format!("={VIEW}:"),
                "-F",
                "#{@pitwall_agent}",
            ])
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect()
    }
}

fn names(n: &[&str]) -> Vec<String> {
    n.iter().map(|s| s.to_string()).collect()
}

fn split(tmux: &Tmux, agents: &[&str]) -> anyhow::Result<()> {
    let child = Child {
        exe: Path::new(BIN),
        workspace: WS,
    };
    views::build_split(tmux, &Selection::MONO, &child, &names(agents))
}

#[test]
fn split_builds_one_titled_pane_per_agent() {
    let Some(f) = fixture(&["E1", "E2", "G1"]) else {
        return;
    };
    split(&f.tmux, &["E1", "E2", "G1"]).unwrap();
    assert_eq!(f.view_panes(), ["E1", "E2", "G1"]);
    let format = f.tmux.run(&[
        "show-options",
        "-w",
        "-v",
        "-t",
        "=pitwall-view:",
        "pane-border-format",
    ]);
    let format = format.unwrap();
    // tmux runs `#()` with the server's environment and cwd, so the title is told its workspace.
    assert!(
        format.contains(&format!("{BIN} --workspace {WS} title #{{@pitwall_agent}}")),
        "{format}"
    );
    // Each pane follows its agent in the same workspace, named rather than resolved.
    let commands = f
        .tmux
        .run(&[
            "list-panes",
            "-t",
            "=pitwall-view:",
            "-F",
            "#{pane_start_command}",
        ])
        .unwrap();
    for agent in ["E1", "E2", "G1"] {
        assert!(
            commands.contains(&format!("--workspace {WS} follow {agent}")),
            "{commands}"
        );
    }
    assert!(!commands.contains("--socket"), "{commands}");
}

#[test]
fn split_replaces_only_its_own_view() {
    let Some(f) = fixture(&["E1", "E2", "engineers-view"]) else {
        return;
    };
    split(&f.tmux, &["E1", "E2"]).unwrap();
    split(&f.tmux, &["E2"]).unwrap();
    assert_eq!(f.view_panes(), ["E2"]);
    assert!(f.tmux.has_session("engineers-view").unwrap());
    assert!(f.tmux.has_session("E1").unwrap());
}

#[test]
fn split_refuses_an_agent_that_is_not_running() {
    let Some(f) = fixture(&["E1"]) else { return };
    let err = split(&f.tmux, &["E1", "E5"]).unwrap_err();
    assert!(err.to_string().contains("E5 is not running"), "{err}");
    assert!(!f.tmux.has_session(VIEW).unwrap());
}

#[test]
fn title_prints_a_coloured_line_for_tmux() {
    let Some(f) = fixture(&["E1"]) else { return };
    let out = f.pitwall(&["title", "E1"]);
    assert!(out.status.success());
    let line = String::from_utf8(out.stdout).unwrap();
    // No session file for this pane, so the screen decides: idle, in the idle colour.
    assert!(
        line.starts_with(&format!(
            "#[fg={},bold] E1 ",
            pitwall::palette::NEON_RAIN.idle
        )),
        "{line}"
    );
    assert!(line.contains("claude · idle"), "{line}");
}

#[test]
fn title_never_fails_for_a_name_it_cannot_read() {
    let Some(f) = fixture(&[]) else { return };
    let out = f.pitwall(&["title", "engineers-view"]);
    assert!(out.status.success());
    assert_eq!(String::from_utf8(out.stdout).unwrap(), " engineers-view ");
}

#[test]
fn status_through_the_binary_sees_only_the_private_server() {
    let Some(f) = fixture(&["E1", "E3"]) else {
        return;
    };
    let out = f.pitwall(&["status", "--json"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let rows: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let names: Vec<&str> = rows
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["E1", "E3"]);
}

#[test]
fn snapshot_through_the_binary_has_every_agent_with_its_label() {
    let Some(f) = fixture(&["E1", "E2"]) else {
        return;
    };
    let labelled = f.pitwall(&["label", "E2", "#12 plan"]);
    assert!(labelled.status.success());
    f.tmux.respawn("E1", f.home.path(), &[], "true").unwrap();
    wait_for("E1's process to exit", || {
        f.tmux
            .list_panes()
            .unwrap()
            .iter()
            .any(|p| p.session == "E1" && p.dead)
    });

    let out = f.pitwall(&["snapshot", "--json"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(doc["updated_at"].as_u64().unwrap() > 0);
    let agents = doc["agents"].as_array().unwrap();
    let seen: Vec<(&str, &str, &str, Option<&str>)> = agents
        .iter()
        .map(|a| {
            (
                a["name"].as_str().unwrap(),
                a["kind"].as_str().unwrap(),
                a["state"].as_str().unwrap(),
                a["label"].as_str(),
            )
        })
        .collect();
    assert_eq!(
        seen,
        [
            ("E1", "claude", "dead", None),
            ("E2", "claude", "idle", Some("#12 plan"))
        ]
    );
}

#[test]
fn open_here_refuses_several_agents() {
    let Some(f) = fixture(&["E1", "E2"]) else {
        return;
    };
    let out = f.pitwall(&["open", "E1", "E2", "--here"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("--here opens one agent"));
}

fn wait_for(what: &str, mut ok: impl FnMut() -> bool) {
    for _ in 0..80 {
        if ok() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    panic!("timed out waiting for {what}");
}

#[test]
fn view_pane_survives_stop_and_reattaches_on_start() {
    let Some(f) = fixture(&["E1", "E2"]) else {
        return;
    };
    split(&f.tmux, &["E1", "E2"]).unwrap();
    let attached_sessions = || -> Vec<String> {
        f.tmux
            .run(&["list-clients", "-F", "#{session_name}"])
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    };
    wait_for("both E1 and E2 to be attached by pitwall-view", || {
        let s = attached_sessions();
        s.iter().any(|x| x == "E1") && s.iter().any(|x| x == "E2")
    });

    // Stopping E1 must keep its pane alive in pitwall-view with a clear status, without touching
    // E2.
    let stop = f.pitwall(&["stop", "E1"]);
    assert!(
        stop.status.success(),
        "{}",
        String::from_utf8_lossy(&stop.stderr)
    );
    wait_for("E1 to detach after stop", || {
        !attached_sessions().iter().any(|x| x == "E1")
    });
    assert_eq!(f.view_panes(), ["E1", "E2"]);
    let e1_pane = f
        .tmux
        .run(&[
            "list-panes",
            "-t",
            "=pitwall-view:",
            "-F",
            "#{@pitwall_agent}\t#{pane_id}\t#{pane_dead}",
        ])
        .unwrap()
        .lines()
        .find(|l| l.starts_with("E1\t"))
        .expect("E1 pane still exists")
        .to_string();
    let parts: Vec<&str> = e1_pane.split('\t').collect();
    assert_eq!(parts[2], "0", "E1 view pane must stay alive");
    wait_for("E1 pane to show stopped state", || {
        f.tmux
            .run(&["capture-pane", "-p", "-t", parts[1]])
            .unwrap_or_default()
            .contains("E1 is stopped")
    });
    assert!(attached_sessions().iter().any(|x| x == "E2"));

    // Starting E1 again must automatically reattach the pane.
    let start = f.pitwall_with(&["start", "E1"], &[("PITWALL_CLAUDE_CMD", "sleep 600")]);
    assert!(
        start.status.success(),
        "{}",
        String::from_utf8_lossy(&start.stderr)
    );
    wait_for("pitwall-view to reattach to E1 after start", || {
        attached_sessions().iter().any(|x| x == "E1")
    });
    assert_eq!(f.view_panes(), ["E1", "E2"]);
    assert!(attached_sessions().iter().any(|x| x == "E2"));

    // Clearing and restarting E2 keep both panes intact and attached. The session file is the
    // proof `clear` asks for that E2 runs Claude Code and is idle.
    f.home.claude_session(&f.tmux, "E2", "idle");
    let clear = f.pitwall(&["clear", "E2"]);
    assert!(
        clear.status.success(),
        "{}",
        String::from_utf8_lossy(&clear.stderr)
    );
    assert_eq!(f.view_panes(), ["E1", "E2"]);
    assert!(attached_sessions().iter().any(|x| x == "E2"));

    let restart = f.pitwall_with(&["restart", "E2"], &[("PITWALL_CLAUDE_CMD", "sleep 600")]);
    assert!(
        restart.status.success(),
        "{}",
        String::from_utf8_lossy(&restart.stderr)
    );
    assert_eq!(f.view_panes(), ["E1", "E2"]);
    assert!(attached_sessions().iter().any(|x| x == "E2"));
}

/// The title reads the workspace's config, not a default one: tmux runs it with the server's
/// environment, which knows no workspace (L10).
#[test]
fn title_takes_the_workspace_theme() {
    let Some(f) = fixture(&["E1"]) else { return };
    let config = std::fs::read_to_string(f.home.config_path()).unwrap();
    f.home
        .write_config(&format!("{config}\n[theme]\nname = \"classic\"\n"));
    let out = f.pitwall(&["title", "E1"]);
    let line = String::from_utf8(out.stdout).unwrap();
    assert!(
        line.starts_with(&format!(
            "#[fg={},bold] E1 ",
            pitwall::palette::CLASSIC.idle
        )),
        "{line}"
    );
}

/// The split's border colours come from the workspace's config, not the one from before
/// workspaces, which this home does not have.
#[test]
fn split_borders_take_the_workspace_theme() {
    let Some(f) = fixture(&["E1", "E2"]) else {
        return;
    };
    let config = std::fs::read_to_string(f.home.config_path()).unwrap();
    f.home
        .write_config(&format!("{config}\n[theme]\nname = \"classic\"\n"));
    // Attaching needs a terminal, which a test has not; the view is built before that.
    f.pitwall(&["open", "E1", "E2", "--split"]);
    assert_eq!(f.view_panes(), ["E1", "E2"]);
    let border = |option: &str| {
        f.tmux
            .run(&[
                "show-options",
                "-w",
                "-v",
                "-t",
                &format!("={VIEW}:"),
                option,
            ])
            .unwrap()
            .trim()
            .to_string()
    };
    let classic = pitwall::palette::CLASSIC;
    assert_eq!(
        border("pane-border-style"),
        format!("fg={}", classic.border)
    );
    assert_eq!(
        border("pane-active-border-style"),
        format!("fg={}", classic.accent)
    );
}
