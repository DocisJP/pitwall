//! Runs against a private tmux server per test, on a socket in a temp folder, so nothing here
//! can reach the agents on the default server whatever names it uses.

use std::path::Path;
use std::process::Command;

use pitwall::tmux::Tmux;

struct Server {
    tmux: Tmux,
    _dir: tempfile::TempDir,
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
        Some(Self { tmux, _dir: dir })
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
