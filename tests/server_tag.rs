//! The server tag (T9, runtime half): the first start tags a workspace's tmux server, and a
//! workspace whose config reaches a server tagged as another's is refused before anything touches
//! it.

mod common;

use std::process::{Command, Output};

use common::{BIN, Home, LOCALE, WS};
use pitwall::tmux::Tmux;
use pitwall::workspace::TAG;

fn config(home: &Home, socket: Option<&str>) -> String {
    let p = |s: &str| home.path().join(s).to_string_lossy().into_owned();
    let tmux = socket.map_or(String::new(), |s| format!("[tmux]\nsocket = \"{s}\"\n\n"));
    format!(
        r#"{tmux}[kind.claude]
prefix = "E"
dir = "{dir}"
config_dir = "{claude}"
command = "claude -n {{name}}"
busy_mark = "esc to interrupt"
"#,
        dir = p(""),
        claude = p("claude"),
    )
}

fn home() -> Option<(Home, Tmux)> {
    if Command::new("tmux").arg("-V").output().is_err() {
        eprintln!("skipped: tmux is not installed");
        return None;
    }
    let home = Home::new();
    std::fs::create_dir_all(home.path().join("claude/sessions")).unwrap();
    home.write_config(&config(&home, None));
    let tmux = home.tmux();
    Some((home, tmux))
}

/// `pitwall -w <ws> <args>` in `home`, with the agent command stubbed.
fn run(home: &Home, ws: &str, args: &[&str]) -> Output {
    let mut cmd = Command::new(BIN);
    for k in LOCALE {
        cmd.env_remove(k);
    }
    cmd.args(["-w", ws])
        .args(args)
        .envs(home.env())
        .env("PITWALL_CLAUDE_CMD", "sleep 600")
        .env_remove("TMUX")
        .env_remove("PITWALL_CONFIG")
        .env_remove("PITWALL_STATE_DIR")
        .env_remove("AG_CONFIG")
        .env_remove("AG_STATE_DIR")
        .output()
        .unwrap()
}

fn ok(out: &Output) {
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn the_first_start_tags_the_server() {
    let Some((home, tmux)) = home() else { return };
    ok(&run(&home, WS, &["status"]));
    assert_eq!(
        tmux.global_option(TAG).unwrap(),
        None,
        "status writes nothing"
    );
    ok(&run(&home, WS, &["start", "E1"]));
    assert_eq!(tmux.global_option(TAG).unwrap().as_deref(), Some(WS));
}

#[test]
fn a_config_that_reaches_another_workspace_server_is_refused() {
    let Some((home, tmux)) = home() else { return };
    ok(&run(&home, WS, &["start", "E1"]));
    // A second workspace whose config was edited by hand to point at the first one's server.
    let prefix = tmux.prefix();
    let ["-S", socket] = &prefix[1..].iter().map(String::as_str).collect::<Vec<_>>()[..] else {
        panic!("the test server is reached by path: {prefix:?}");
    };
    let other = home.config_path().with_file_name("b.toml");
    std::fs::write(&other, config(&home, Some(socket))).unwrap();
    for args in [
        &["status"][..],
        &["start", "E2"],
        &["stop", "E1"],
        &["title", "E1"],
    ] {
        let out = run(&home, "b", args);
        let stderr = String::from_utf8_lossy(&out.stderr);
        if args[0] == "title" {
            // tmux shows a title whatever happens: only the bare name, none of the agent's state.
            assert_eq!(String::from_utf8_lossy(&out.stdout), " E1 ");
            continue;
        }
        assert!(
            !out.status.success(),
            "{args:?} ran on another workspace's server"
        );
        assert!(
            stderr.contains(&format!("belongs to workspace {WS}, not b")),
            "{args:?}: {stderr}"
        );
    }
    assert!(tmux.has_session("E1").unwrap(), "E1 untouched");
    assert!(!tmux.has_session("E2").unwrap(), "nothing started");
    assert_eq!(tmux.global_option(TAG).unwrap().as_deref(), Some(WS));
    ok(&run(&home, WS, &["status"]));
}

#[test]
fn an_untagged_server_with_agents_is_adopted_by_the_next_start() {
    let Some((home, tmux)) = home() else { return };
    // A server started before tags existed: agents run, no tag.
    tmux.new_session("E1", home.path(), &[], "sleep 600")
        .unwrap();
    ok(&run(&home, WS, &["status"]));
    assert_eq!(tmux.global_option(TAG).unwrap(), None);
    let out = run(&home, WS, &["start", "E1"]);
    ok(&out);
    assert!(String::from_utf8_lossy(&out.stdout).contains("E1 already runs"));
    assert_eq!(tmux.global_option(TAG).unwrap().as_deref(), Some(WS));
}
