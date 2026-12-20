//! Which pane a GitHub write is confirmed from (`docs/design/github.md` section 7.3), against a
//! private tmux server per test, so nothing here reaches the user's own servers.

use std::path::Path;
use std::process::Command;

use pitwall::config::Config;
use pitwall::github::confirm;
use pitwall::kinds::Ctx;
use pitwall::labels::Labels;
use pitwall::tmux::Tmux;

struct Server {
    ctx: Ctx,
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
        let tmux = Tmux::new(dir.path().join("sock").to_str().unwrap()).unwrap();
        let config = Config::builtin(Path::new("/home/x"), None);
        Some(Self {
            ctx: Ctx::new(config, tmux, Labels::default()),
            _dir: dir,
        })
    }

    fn tmux(&self) -> &Tmux {
        &self.ctx.tmux
    }

    /// `$TMUX` and `$TMUX_PANE` as a process in `session`'s pane sees them.
    fn env_in(&self, session: &str) -> (String, String) {
        let out = self
            .tmux()
            .run(&[
                "display-message",
                "-p",
                "-t",
                &format!("={session}:"),
                "#{socket_path},#{pid},#{session_id}\t#{pane_id}",
            ])
            .unwrap();
        let (tmux, pane) = out.trim().split_once('\t').unwrap();
        (tmux.to_owned(), pane.to_owned())
    }

    fn agent_pane(&self, tmux: Option<&str>, pane: Option<&str>) -> Option<String> {
        confirm::agent_pane(&self.ctx, tmux, pane).unwrap()
    }
}

impl Drop for Server {
    #[expect(
        clippy::let_underscore_must_use,
        reason = "best-effort cleanup: the server may already be gone"
    )]
    fn drop(&mut self) {
        let _ = self.tmux().run(&["kill-server"]);
    }
}

const SLEEP: &str = "sleep 600";

#[test]
fn an_agents_pane_is_found_and_refused() {
    let Some(s) = Server::new() else { return };
    s.tmux()
        .new_session("E1", Path::new("/"), &[], SLEEP)
        .unwrap();
    s.tmux()
        .new_session("notes", Path::new("/"), &[], SLEEP)
        .unwrap();

    let (tmux, pane) = s.env_in("E1");
    let agent = s.agent_pane(Some(&tmux), Some(&pane));
    assert_eq!(agent.as_deref(), Some("E1"));
    let e = confirm::panel(agent.as_deref(), &["gh", "pr", "ready", "57"], None)
        .unwrap_err()
        .to_string();
    assert!(e.contains(confirm::IN_AGENT_PANE), "{e}");

    let (tmux, pane) = s.env_in("notes");
    assert_eq!(
        s.agent_pane(Some(&tmux), Some(&pane)),
        None,
        "a session that is not an agent's"
    );
}

#[test]
fn a_pane_on_another_server_is_not_an_agents() {
    let Some(s) = Server::new() else { return };
    s.tmux()
        .new_session("E1", Path::new("/"), &[], SLEEP)
        .unwrap();
    let (tmux, pane) = s.env_in("E1");
    // The same pane id under another server's pid: pane ids are only unique per server.
    let (socket, rest) = tmux.split_once(',').unwrap();
    let (pid, index) = rest.split_once(',').unwrap();
    let other = format!("{socket},{}0,{index}", pid);
    assert_eq!(s.agent_pane(Some(&other), Some(&pane)), None);
}

#[test]
fn outside_tmux_or_with_no_server_there_is_no_agents_pane() {
    let Some(s) = Server::new() else { return };
    assert_eq!(s.agent_pane(None, None), None);
    assert_eq!(s.agent_pane(Some(""), Some("%0")), None);
    assert_eq!(s.agent_pane(Some("/tmp/x,1,0"), None), None);
    // The workspace's server is not running.
    assert_eq!(s.agent_pane(Some("/tmp/x,1,0"), Some("%0")), None);
}
