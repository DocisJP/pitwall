//! An agent with a name and a command of its own, `[agent.Manager]`, through the real binary on a
//! private tmux server. Its command is a stand-in that adds a line to `runs` each time it starts.

mod common;

use std::path::Path;
use std::process::{Command, Output};

use pitwall::tmux::Tmux;
use serde_json::Value;

struct Fixture {
    tmux: Tmux,
    home: common::Home,
}

fn fixture() -> Option<Fixture> {
    fixture_with("")
}

/// `rest` goes at the end of `[kind.claude]`.
fn fixture_with(rest: &str) -> Option<Fixture> {
    if Command::new("tmux").arg("-V").output().is_err() {
        eprintln!("skipped: tmux is not installed");
        return None;
    }
    let home = common::Home::new();
    let root = home.path();
    std::fs::create_dir_all(root.join("lead")).unwrap();
    home.write_config(&format!(
        r#"
[kind.claude]
prefix = "E"
dir = "{dir}"
config_dir = "{dir}/claude"
command = "sh -c 'exec sleep 600' {{name}}"
busy_mark = "esc to interrupt"
{rest}

[agent.Manager]
kind = "claude"
dir = "{dir}/lead"
command = "sh -c 'echo $0$A_KEY >> runs; exec cat' {{name}}"
"#,
        dir = root.display(),
    ));
    let tmux = home.tmux();
    Some(Fixture { tmux, home })
}

impl Fixture {
    fn pitwall(&self, args: &[&str]) -> Output {
        self.home.pitwall(args).output().unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let out = self.pitwall(args);
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{args:?}: {err}");
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn refused(&self, args: &[&str]) -> String {
        let out = self.pitwall(args);
        assert!(!out.status.success(), "{args:?} was not refused");
        String::from_utf8_lossy(&out.stderr).into_owned()
    }

    fn start_manager(&self) {
        self.ok(&["start", "Manager"]);
        common::wait_for_command(&self.tmux, "Manager", "cat");
    }

    fn pid(&self, name: &str) -> u32 {
        let panes = self.tmux.list_panes().unwrap();
        panes.into_iter().find(|p| p.session == name).unwrap().pid
    }

    fn runs(&self) -> String {
        std::fs::read_to_string(self.home.path().join("lead/runs")).unwrap()
    }

    fn rows(&self) -> Vec<Value> {
        serde_json::from_str(&self.ok(&["status", "--json"])).unwrap()
    }
}

/// The session and transcript are the claude fixtures', so the row has all a claude agent's has.
#[test]
fn a_named_agent_shows_first_with_its_state_model_and_cost() {
    let Some(f) = fixture() else { return };
    let row = &f.rows()[0];
    assert_eq!(row["name"], "Manager", "listed before it ever ran");
    assert_eq!(row["state"], "stopped");

    f.ok(&["up", "claude", "1"]);
    f.start_manager();
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/claude");
    let claude = f.home.path().join("claude");
    let project = "projects/-home-test-work";
    let transcript = "11111111-aaaa-4bbb-8ccc-000000000001.jsonl";
    std::fs::create_dir_all(claude.join("sessions")).unwrap();
    std::fs::create_dir_all(claude.join(project)).unwrap();
    for (from, to) in [
        (
            "sessions/4242.json".into(),
            format!("sessions/{}.json", f.pid("Manager")),
        ),
        (
            format!("{project}/{transcript}"),
            format!("{project}/{transcript}"),
        ),
    ] {
        std::fs::copy(fixtures.join(from), claude.join(to)).unwrap();
    }

    let rows = f.rows();
    let names: Vec<_> = rows.iter().map(|r| r["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["Manager", "E1"]);
    assert_eq!(rows[0]["kind"], "claude");
    assert_eq!(rows[0]["state"], "working");
    assert!(rows[0]["model"].is_string(), "{}", rows[0]);
    assert!(rows[0]["cost"]["usd"].as_f64().unwrap() > 0.0);
    let dir = f.home.path().join("lead");
    assert_eq!(rows[0]["dir"], *dir.to_string_lossy());
    let snapshot: Value = serde_json::from_str(&f.ok(&["snapshot", "--json"])).unwrap();
    assert_eq!(snapshot["agents"][0]["name"], "Manager");
    assert_eq!(snapshot["agents"][0]["state"], "working");
}

#[test]
fn up_never_starts_or_touches_a_named_agent() {
    let Some(f) = fixture() else { return };
    f.ok(&["up", "claude", "1"]);
    assert!(!f.tmux.has_session("Manager").unwrap());
    f.start_manager();
    let pid = f.pid("Manager");
    f.ok(&["up", "claude", "2"]);
    assert_eq!(f.pid("Manager"), pid);
    assert_eq!(f.runs(), "Manager\n");
    assert!(f.ok(&["start", "Manager"]).contains("already runs"));
    assert_eq!(f.runs(), "Manager\n");
}

#[test]
fn restart_runs_the_agents_own_command_again() {
    let Some(f) = fixture() else { return };
    f.start_manager();
    let pid = f.pid("Manager");
    let said = f.ok(&["restart", "Manager"]);
    assert!(said.contains("its own command"), "{said}");
    common::wait_for_command(&f.tmux, "Manager", "cat");
    assert_ne!(f.pid("Manager"), pid);
    assert_eq!(f.runs(), "Manager\nManager\n");
    f.ok(&["stop", "Manager"]);
    assert!(!f.tmux.has_session("Manager").unwrap());
}

/// The agent is idle, so nothing but its name stands in the way.
#[test]
fn clear_and_an_issue_are_refused_and_type_nothing() {
    let Some(f) = fixture() else { return };
    f.start_manager();
    f.home.claude_session(&f.tmux, "Manager", "idle");
    for args in [
        &["clear", "Manager"][..],
        &["assign", "Manager", "--issue", "1"],
    ] {
        let err = f.refused(args);
        assert!(err.contains("not offered for Manager"), "{args:?}: {err}");
    }
    assert_eq!(f.tmux.capture("Manager", 20).unwrap().trim(), "");
}

#[test]
fn a_named_agent_gets_its_kinds_key() {
    let Some(f) = fixture_with(r#"secret_env = { A_KEY = ["echo", "-dummy"] }"#) else {
        return;
    };
    f.start_manager();
    assert_eq!(f.runs(), "Manager-dummy\n");
}
