//! Runs against a private tmux server per test, on a socket in a temp folder, so nothing here
//! can reach the agents on the default server whatever names it uses.

mod common;

use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use pitwall::config::Config;
use pitwall::kinds::{self, Ctx};
use pitwall::labels::Labels;
use pitwall::tmux::Tmux;

struct Server {
    tmux: Tmux,
    dir: tempfile::TempDir,
}

impl Server {
    /// `None`, with a note, where tmux is not installed.
    fn new() -> Option<Self> {
        if Command::new("tmux").arg("-V").output().is_err() {
            eprintln!("skipped: tmux is not installed");
            return None;
        }
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("sock");
        let tmux = Tmux::new(socket.to_str().unwrap()).unwrap();
        Some(Self { tmux, dir })
    }
}

impl Drop for Server {
    #[expect(
        clippy::let_underscore_must_use,
        reason = "best-effort cleanup: the server may already be gone"
    )]
    fn drop(&mut self) {
        let _ = self.tmux.run(&["kill-server"]);
    }
}

const SLEEP: &str = "sleep 600";

#[test]
fn no_server_means_no_sessions() {
    let Some(s) = Server::new() else { return };
    assert!(!s.tmux.has_session("T1").unwrap());
    assert!(s.tmux.list_panes().unwrap().is_empty());
}

/// A server stays up after its last session ends until its last client has left. The client here
/// waits on a job, so the server is closing for as long as the job runs: until its file goes,
/// with the temp folder at the latest.
#[test]
fn a_closing_server_has_no_sessions() {
    let Some(s) = Server::new() else { return };
    s.tmux
        .new_session("T1", Path::new("/"), &[], SLEEP)
        .unwrap();
    let running = s.dir.path().join("running");
    let prefix = s.tmux.prefix();
    let mut client = Command::new(&prefix[0])
        .args(&prefix[1..])
        .arg("run-shell")
        .arg(format!(
            "f='{}'; touch \"$f\"; while [ -e \"$f\" ]; do sleep 0.05; done",
            running.display()
        ))
        .spawn()
        .unwrap();
    while !running.exists() {
        assert!(client.try_wait().unwrap().is_none(), "the client left");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    s.tmux.kill_session("T1").unwrap();

    let raw = s.tmux.run(&["has-session", "-t", "=T1"]).unwrap_err();
    let has = s.tmux.has_session("T1");
    let panes = s.tmux.list_panes();
    let option = s.tmux.global_option("@pitwall_probe");
    std::fs::remove_file(&running).unwrap();
    client.wait().unwrap();

    assert!(raw.to_string().ends_with("no current target"), "{raw}");
    assert!(!has.unwrap());
    assert!(panes.unwrap().is_empty());
    assert_eq!(option.unwrap(), None);
}

/// A server that exits before it reads the command drops the connection, as this socket does.
#[test]
fn a_server_that_goes_away_has_no_sessions() {
    let Some(s) = Server::new() else { return };
    let listener = UnixListener::bind(s.dir.path().join("sock")).unwrap();
    std::thread::spawn(move || listener.incoming().for_each(drop));

    let raw = s.tmux.run(&["has-session", "-t", "=T1"]).unwrap_err();
    assert!(
        raw.to_string().ends_with("server exited unexpectedly"),
        "{raw}"
    );
    assert!(!s.tmux.has_session("T1").unwrap());
    assert!(s.tmux.list_panes().unwrap().is_empty());
    assert_eq!(s.tmux.global_option("@pitwall_probe").unwrap(), None);
}

/// A socket path that leads nowhere valid proves nothing about sessions.
#[test]
fn a_socket_that_cannot_be_opened_is_an_error() {
    let Some(s) = Server::new() else { return };
    std::fs::write(s.dir.path().join("file"), "").unwrap();
    let socket = s.dir.path().join("file/sock");
    let tmux = Tmux::new(socket.to_str().unwrap()).unwrap();
    assert!(tmux.has_session("T1").is_err());
    assert!(tmux.list_panes().is_err());
    assert!(tmux.global_option("@pitwall_probe").is_err());
}

#[test]
fn start_list_and_stop() {
    let Some(s) = Server::new() else { return };
    let env = [("PITWALL_PROBE".to_string(), "1".to_string())];
    s.tmux
        .new_session("T1", Path::new("/"), &env, SLEEP)
        .unwrap();
    s.tmux
        .new_session("T10", Path::new("/"), &[], SLEEP)
        .unwrap();

    assert!(s.tmux.has_session("T1").unwrap());
    // `=` matches exactly: T1 never answers for T10 or the other way round.
    assert!(!s.tmux.has_session("T").unwrap());

    let mut panes = s.tmux.list_panes().unwrap();
    panes.sort_by(|a, b| a.session.cmp(&b.session));
    assert_eq!(
        panes.iter().map(|p| p.session.as_str()).collect::<Vec<_>>(),
        ["T1", "T10"]
    );
    assert!(panes.iter().all(|p| !p.dead && p.pid > 0));

    let shown = s
        .tmux
        .run(&["show-environment", "-t", "=T1", "PITWALL_PROBE"])
        .unwrap();
    assert_eq!(shown.trim(), "PITWALL_PROBE=1");
    let remain = s
        .tmux
        .run(&["show-options", "-w", "-v", "-t", "=T1:", "remain-on-exit"])
        .unwrap();
    assert_eq!(remain.trim(), "on");

    s.tmux.kill_session("T1").unwrap();
    assert!(!s.tmux.has_session("T1").unwrap());
    assert!(s.tmux.has_session("T10").unwrap());
}

#[test]
fn a_dead_pane_stays_and_respawns() {
    let Some(s) = Server::new() else { return };
    s.tmux
        .new_session("T1", Path::new("/"), &[], "true")
        .unwrap();
    // remain-on-exit is set just after the session starts, so `true` may exit before it; give
    // it a command that outlives the option, then end it.
    s.tmux
        .respawn("T1", Path::new("/"), &[], "sleep 0.3")
        .unwrap();
    let dead = (0..40).any(|_| {
        std::thread::sleep(std::time::Duration::from_millis(100));
        s.tmux
            .list_panes()
            .unwrap()
            .iter()
            .any(|p| p.session == "T1" && p.dead)
    });
    assert!(dead, "the pane should stay, dead, after its process exits");

    s.tmux.respawn("T1", Path::new("/"), &[], SLEEP).unwrap();
    let panes = s.tmux.list_panes().unwrap();
    assert!(panes.iter().any(|p| p.session == "T1" && !p.dead));
}

#[test]
fn types_a_line_and_captures_it() {
    let Some(s) = Server::new() else { return };
    s.tmux
        .new_session("T1", Path::new("/"), &[], "cat")
        .unwrap();
    s.tmux.type_line("T1", "hello from pitwall").unwrap();
    let seen = (0..40).any(|_| {
        std::thread::sleep(std::time::Duration::from_millis(50));
        s.tmux
            .capture("T1", 20)
            .unwrap()
            .contains("hello from pitwall")
    });
    assert!(seen);
}

#[test]
fn user_options_survive_a_respawn() {
    let Some(s) = Server::new() else { return };
    s.tmux
        .new_session("T1", Path::new("/"), &[], SLEEP)
        .unwrap();
    assert_eq!(s.tmux.session_option("T1", "@pitwall_dir").unwrap(), None);
    s.tmux
        .set_session_option("T1", "@pitwall_dir", "/tmp/some dir")
        .unwrap();
    s.tmux.respawn("T1", Path::new("/"), &[], SLEEP).unwrap();
    assert_eq!(
        s.tmux
            .session_option("T1", "@pitwall_dir")
            .unwrap()
            .as_deref(),
        Some("/tmp/some dir")
    );
}

#[test]
fn errors_carry_tmux_message() {
    let Some(s) = Server::new() else { return };
    s.tmux
        .new_session("T1", Path::new("/"), &[], SLEEP)
        .unwrap();
    let err = s.tmux.kill_session("NOPE").unwrap_err().to_string();
    assert!(
        err.contains("kill-session") && err.contains("NOPE"),
        "{err}"
    );
}

#[test]
fn global_options_read_none_until_set_and_never_start_a_server() {
    let Some(s) = Server::new() else { return };
    assert_eq!(s.tmux.global_option("@pitwall_probe").unwrap(), None);
    assert!(s.tmux.set_global_option("@pitwall_probe", "a").is_err());
    assert!(s.tmux.list_panes().unwrap().is_empty(), "no server started");
    s.tmux
        .new_session("T1", Path::new("/"), &[], SLEEP)
        .unwrap();
    assert_eq!(s.tmux.global_option("@pitwall_probe").unwrap(), None);
    s.tmux.set_global_option("@pitwall_probe", "a b").unwrap();
    assert_eq!(
        s.tmux.global_option("@pitwall_probe").unwrap().as_deref(),
        Some("a b")
    );
}

/// The user splits the agent's window and opens another one, so the active pane is not the agent's.
#[test]
fn a_respawn_replaces_the_agents_own_pane_whichever_is_active() {
    let Some(s) = Server::new() else { return };
    let new = |name: &str| s.tmux.new_session(name, Path::new("/"), &[], SLEEP);
    new("T1").unwrap();
    new("T10").unwrap();
    let panes = || -> Vec<(String, String)> {
        let format = "#{pane_id} #{pane_pid}";
        let out = s.tmux.run(&["list-panes", "-s", "-t", "=T1", "-F", format]);
        out.unwrap()
            .lines()
            .map(|l| l.split_once(' ').unwrap())
            .map(|(id, pid)| (id.to_owned(), pid.to_owned()))
            .collect()
    };
    let agent = panes().remove(0);
    // `-b` puts the new pane first, so the agent's is not the first by position either.
    for split in [
        &["split-window", "-b", "-t", "=T1:", SLEEP][..],
        &["new-window", "-t", "=T1:", SLEEP],
    ] {
        s.tmux.run(split).unwrap();
        let before = panes();
        s.tmux.respawn("T1", Path::new("/"), &[], SLEEP).unwrap();
        let after = panes();
        assert_eq!(before.len(), after.len());
        for (old, new) in before.iter().zip(&after) {
            assert_eq!(old.0, new.0);
            assert_eq!(old.1 != new.1, old.0 == agent.0, "{before:?} {after:?}");
        }
    }
}

/// With the real time limit, through a command that lists panes and one that starts a session.
#[test]
fn a_tmux_that_hangs_does_not_hang_pitwall() {
    let home = common::Home::new();
    home.write_config("[kind.generic.repl]\nprefix = \"R\"\ndir = \"/\"\ncommand = \"cat\"\n");
    let write = |name: &str, body: &str| {
        let path = home.path().join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, PermissionsExt::from_mode(0o700)).unwrap();
        path
    };
    let list = write("list", "case \"$*\" in *list-panes*) exec sleep 60 ;; esac");
    let start = write(
        "start",
        "case \"$*\" in *new-session*) exec sleep 60 ;; *has-session*) \
         echo \"can't find session: R1\" >&2; exit 1 ;; esac",
    );
    std::thread::scope(|s| {
        for (tmux, args, hung) in [
            (&list, &["status"][..], "tmux list-panes did not finish"),
            (&start, &["start", "R1"], "tmux new-session did not finish"),
        ] {
            let mut pitwall = home.pitwall(args);
            pitwall.env("PITWALL_TMUX", tmux);
            s.spawn(move || {
                let start = Instant::now();
                let out = pitwall.output().unwrap();
                let err = String::from_utf8_lossy(&out.stderr);
                assert!(!out.status.success(), "{args:?}");
                assert!(err.contains(hung) && err.contains("in 10 s"), "{err}");
                assert!(start.elapsed() < Duration::from_secs(40), "{args:?}");
            });
        }
    });
}

/// Draws an idle prompt, then `lines` more lines, and stays. Not a shell, which is never idle.
fn draws_a_prompt(before: &str, lines: u32) -> String {
    format!(
        "exec awk 'BEGIN {{ printf \"{before}\"; print \"Ask anything…\"; \
         for (i = 0; i < {lines}; i++) print \"line\"; print \"drawn\"; fflush(); \
         system(\"sleep 600\") }}'"
    )
}

/// The old agent's prompt proves nothing about a new one that takes 300 ms to draw: not from the
/// history, where it is within the lines a kind looks at, nor from the screen, plain or alternate.
#[test]
fn an_agent_that_is_slow_to_draw_is_never_idle_on_the_old_ones_prompt() {
    const STARTS: u32 = 20;
    let slow = "exec awk 'BEGIN { system(\"sleep 0.3\"); print \"booting\"; fflush(); \
                system(\"sleep 600\") }'";
    if Server::new().is_none() {
        return;
    }
    let check = |kind: &str, old: &str| {
        let home = common::Home::new();
        let root = home.path().display();
        let config = match kind {
            // With no database there is no idle, so it has one, with no row for the session.
            "opencode" => {
                std::fs::create_dir(home.path().join("oc")).unwrap();
                let made = Command::new("sqlite3")
                    .arg(home.path().join("oc/opencode.db"))
                    .arg(format!(
                        "\n{}",
                        include_str!("fixtures/opencode/schema.sql")
                    ))
                    .status();
                assert!(made.unwrap().success());
                format!("[kind.opencode]\ndata_dir = \"{root}/oc\"\ncommand = \"x {{session}}\"")
            }
            _ => "[kind.generic.repl]\ncommand = \"x\"\nidle_marks = [\"Ask anything\"]".into(),
        };
        let config = format!("{config}\nprefix = \"E\"\ndir = \"{root}\"\n");
        let config = Config::from_toml(&config, home.path()).unwrap();
        let tmux = home.tmux();
        let ctx = Ctx::new(config, tmux.clone(), Labels::default());
        tmux.new_session("E1", home.path(), &[], SLEEP).unwrap();
        tmux.set_session_option("E1", "@pitwall_session", "ses_1")
            .unwrap();
        let shows = |text: &str| tmux.capture("E1", 0).unwrap().contains(text);
        let (mut idle, mut looks) = (0, 0);
        for _ in 0..STARTS {
            tmux.respawn("E1", home.path(), &[], old).unwrap();
            let deadline = Instant::now() + Duration::from_secs(10);
            while !shows("drawn") {
                assert!(Instant::now() < deadline, "the old agent never drew");
                std::thread::sleep(Duration::from_millis(5));
            }
            tmux.respawn("E1", home.path(), &[], slow).unwrap();
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut was_idle = false;
            while !shows("booting") {
                assert!(Instant::now() < deadline, "the new agent never drew");
                was_idle |= kinds::require_idle_agent(&ctx, "E1", "not assigned").is_ok();
                looks += 1;
            }
            idle += u32::from(was_idle);
        }
        assert!(looks >= STARTS, "{kind}: looked {looks} times");
        assert_eq!(idle, 0, "{kind}: false idles in {STARTS} starts of {old}");
    };
    let sqlite = Command::new("sqlite3").arg("-version").output().is_ok();
    if !sqlite {
        eprintln!("skipped: sqlite3 is not installed");
    }
    // In a pane of 24 rows, 30 lines push the prompt and 8 more into the history.
    let olds = [
        draws_a_prompt("", 29),
        draws_a_prompt("", 0),
        draws_a_prompt("Ask anything…\\n\\033[?1049h", 0),
    ];
    std::thread::scope(|s| {
        for kind in ["generic", "opencode"] {
            for old in olds.iter().filter(|_| kind != "opencode" || sqlite) {
                s.spawn(move || check(kind, old));
            }
        }
    });
}
