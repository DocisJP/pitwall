//! The isolation suite of docs/design/workspaces.md (T1-T7, T9-T10): two workspaces, `a` and `b`,
//! each with an agent named E1 on its own private tmux server, through the real binary. Nothing
//! one does may show in, or reach, the other: agents, status, snapshot, labels, events, watch,
//! assign, the view and the server tag.
//!
//! Hermetic: one temp dir is `HOME`, `XDG_CONFIG_HOME`, `XDG_STATE_HOME` and `TMUX_TMPDIR`, so the
//! derived `-L pitwall-<name>` sockets live inside it and never meet the user's servers.

use std::fs;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::{Child as Process, Command, Output, Stdio};
use std::time::{Duration, Instant};

use pitwall::labels::Labels;
use pitwall::palette::Selection;
use pitwall::tmux::Tmux;
use pitwall::views::{self, Child, Tabs, VIEW};
use pitwall::workspace::TAG;

const BIN: &str = env!("CARGO_BIN_EXE_pitwall");
const BOTH: [&str; 2] = ["a", "b"];
const QUESTION: &str = "Do you want to proceed?";

/// The agent each `start` runs in place of Claude Code: it asks for bracketed paste (so `assign`
/// accepts it), keeps what it is sent in `received`, and shows a permission dialog once a file
/// `ask` appears. Both paths are relative to the agent's folder, which is its workspace's own.
const STAND_IN: &str = r"printf '\033[?2004h'; (while [ ! -e ask ]; do sleep 0.1; done; echo 'Do you want to proceed?') & exec cat > received";

/// Variables the binary refuses (from before workspaces) or that would point it elsewhere.
const UNSET: [&str; 10] = [
    "TMUX",
    // tmux rewrites what it prints for a client with no UTF-8 locale: run as such a host does.
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "CLAUDE_CONFIG_DIR",
    "PITWALL_TMUX",
    "PITWALL_CONFIG",
    "PITWALL_STATE_DIR",
    "AG_CONFIG",
    "AG_STATE_DIR",
];

struct Pair {
    _dir: tempfile::TempDir,
    /// The temp dir as tmux sees it (`/tmp` is `/private/tmp` on macOS).
    root: PathBuf,
}

impl Drop for Pair {
    #[expect(
        clippy::let_underscore_must_use,
        reason = "best-effort cleanup: the server may already be gone"
    )]
    fn drop(&mut self) {
        for ws in BOTH {
            let _ = self.tmux(ws).run(&["kill-server"]);
        }
    }
}

impl Pair {
    /// Workspaces `a` and `b`, made with `workspace new --from`, each with `kind.claude`, prefix
    /// `E`, its own agent folder and its own Claude config dir. Nothing runs yet.
    fn new() -> Option<Self> {
        if Command::new("tmux").arg("-V").output().is_err() {
            eprintln!("skipped: tmux is not installed");
            return None;
        }
        // Short on purpose: a unix socket path has about 100 bytes.
        let dir = tempfile::Builder::new()
            .prefix("pw")
            .tempdir_in("/tmp")
            .unwrap();
        let root = dir.path().canonicalize().unwrap();
        let pair = Self { _dir: dir, root };
        fs::create_dir(pair.path("home")).unwrap();
        for ws in BOTH {
            fs::create_dir_all(pair.path(&format!("claude-{ws}/sessions"))).unwrap();
            fs::create_dir(pair.dir(ws)).unwrap();
            let from = pair.path(&format!("{ws}.toml"));
            fs::write(
                &from,
                format!(
                    "[kind.claude]\nprefix = \"E\"\ndir = \"{dir}\"\nconfig_dir = \"{claude}\"\n\
                     command = \"claude -n {{name}}\"\nbusy_mark = \"esc to interrupt\"\n",
                    dir = pair.dir(ws).display(),
                    claude = pair.path(&format!("claude-{ws}")).display(),
                ),
            )
            .unwrap();
            pair.ok_bare(&["workspace", "new", ws, "--from", from.to_str().unwrap()]);
        }
        Some(pair)
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.root.join(rel)
    }

    /// The folder `ws`'s agents run in.
    fn dir(&self, ws: &str) -> PathBuf {
        self.path(ws)
    }

    fn state_dir(&self, ws: &str) -> PathBuf {
        self.path(&format!("state/pitwall/{ws}"))
    }

    fn env(&self) -> Vec<(&'static str, PathBuf)> {
        vec![
            ("HOME", self.path("home")),
            ("XDG_CONFIG_HOME", self.path("config")),
            ("XDG_STATE_HOME", self.path("state")),
            ("TMUX_TMPDIR", self.root.clone()),
        ]
    }

    /// The binary in this home, outside tmux, from the temp root (no marker there), with no
    /// `--workspace` of its own.
    fn bare(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(BIN);
        cmd.args(args)
            .envs(self.env())
            .env("PITWALL_CLAUDE_CMD", STAND_IN)
            .current_dir(&self.root);
        for var in UNSET {
            cmd.env_remove(var);
        }
        cmd
    }

    /// `pitwall -w <ws> <args>`.
    fn cmd(&self, ws: &str, args: &[&str]) -> Command {
        let mut cmd = self.bare(&["-w", ws]);
        cmd.args(args);
        cmd
    }

    fn run(&self, ws: &str, args: &[&str]) -> Output {
        self.cmd(ws, args).output().unwrap()
    }

    fn ok_bare(&self, args: &[&str]) -> String {
        expect_ok(args, self.bare(args).output().unwrap())
    }

    /// Stdout of `-w <ws> <args>`, which must succeed.
    fn ok(&self, ws: &str, args: &[&str]) -> String {
        expect_ok(args, self.run(ws, args))
    }

    /// Stderr of `-w <ws> <args>`, which must fail.
    fn err(&self, ws: &str, args: &[&str]) -> String {
        expect_err(args, &self.run(ws, args))
    }

    fn json(&self, ws: &str, args: &[&str]) -> serde_json::Value {
        serde_json::from_str(&self.ok(ws, args)).unwrap()
    }

    /// The socket `-L pitwall-<ws>` derives under `TMUX_TMPDIR`.
    fn socket(&self, ws: &str) -> PathBuf {
        let uid = fs::metadata(&self.root).unwrap().uid();
        self.path(&format!("tmux-{uid}/pitwall-{ws}"))
    }

    /// `ws`'s server, reached by path, so the test never resolves anything itself.
    fn tmux(&self, ws: &str) -> Tmux {
        let socket = self.socket(ws);
        // `-L` refuses a socket folder others can read; `-S` does not create it.
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(socket.parent().unwrap())
            .unwrap();
        Tmux::new(&socket.to_string_lossy()).unwrap()
    }

    /// `-w a start E1` and `-w b start E1`, then a moment for the stand-ins to ask for bracketed
    /// paste before anything reads a pane.
    fn start_both(&self) {
        for ws in BOTH {
            self.ok(ws, &["start", "E1"]);
        }
        std::thread::sleep(Duration::from_millis(300));
    }

    /// Gives `ws`'s E1 a Claude Code session file that says idle: the proof `assign` and `clear`
    /// ask for before typing.
    fn idle_session(&self, ws: &str) {
        let pid = self
            .tmux(ws)
            .list_panes()
            .unwrap()
            .into_iter()
            .find(|p| p.session == "E1")
            .unwrap()
            .pid;
        let file = serde_json::json!({
            "pid": pid,
            "sessionId": "00000000-0000-4000-8000-000000000001",
            "cwd": self.dir(ws).to_string_lossy(),
            "status": "idle",
        });
        fs::write(
            self.path(&format!("claude-{ws}/sessions/{pid}.json")),
            file.to_string(),
        )
        .unwrap();
    }

    /// Makes `ws`'s E1 show the permission dialog.
    fn ask(&self, ws: &str) {
        fs::write(self.dir(ws).join("ask"), "").unwrap();
    }

    fn received(&self, ws: &str) -> String {
        fs::read_to_string(self.dir(ws).join("received")).unwrap_or_default()
    }

    fn labels(&self, ws: &str) -> Labels {
        Labels::load(&Labels::path(&self.state_dir(ws))).unwrap()
    }

    fn events(&self, ws: &str) -> Vec<serde_json::Value> {
        let doc = self.json(ws, &["events", "--json"]);
        assert_eq!(doc["workspace"], ws);
        doc["events"].as_array().unwrap().clone()
    }

    /// `ws`'s agents by name, from `status --json`.
    fn status(&self, ws: &str) -> Vec<serde_json::Value> {
        self.json(ws, &["status", "--json"])
            .as_array()
            .unwrap()
            .clone()
    }
}

fn expect_ok(args: &[&str], out: Output) -> String {
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

fn expect_err(args: &[&str], out: &Output) -> String {
    assert!(!out.status.success(), "{args:?} succeeded");
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn names(rows: &[serde_json::Value]) -> Vec<&str> {
    rows.iter().map(|r| r["name"].as_str().unwrap()).collect()
}

fn row<'a>(rows: &'a [serde_json::Value], name: &str) -> &'a serde_json::Value {
    rows.iter()
        .find(|r| r["name"] == name)
        .unwrap_or_else(|| panic!("no {name} in {rows:?}"))
}

fn wait_for(what: &str, timeout: Duration, mut ok: impl FnMut() -> bool) {
    let started = Instant::now();
    while started.elapsed() < timeout {
        if ok() {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("timed out waiting for {what}");
}

/// A `watch` running in the background, killed if the test ends first.
struct Watch(Process);

impl Watch {
    fn spawn(pair: &Pair, ws: &str) -> Self {
        let child = pair
            .cmd(ws, &["watch"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        Self(child)
    }

    fn running(&mut self) -> bool {
        self.0.try_wait().unwrap().is_none()
    }

    /// Its output, once it exits within `timeout`.
    fn wait(mut self, timeout: Duration) -> String {
        wait_for("watch to exit", timeout, || !self.running());
        let mut out = String::new();
        std::io::Read::read_to_string(self.0.stdout.as_mut().unwrap(), &mut out).unwrap();
        assert!(self.0.wait().unwrap().success(), "watch failed: {out}");
        out
    }
}

impl Drop for Watch {
    #[expect(
        clippy::let_underscore_must_use,
        reason = "best-effort cleanup: the process may already be gone"
    )]
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn t1_the_same_agent_name_starts_in_both_workspaces_each_on_its_own_server() {
    let Some(p) = Pair::new() else { return };
    for ws in BOTH {
        let out = p.ok(ws, &["start", "E1"]);
        assert!(!out.contains("already runs"), "-w {ws}: {out}");
    }
    for ws in BOTH {
        let tmux = p.tmux(ws);
        assert!(tmux.has_session("E1").unwrap(), "{ws} has no E1");
        assert_eq!(tmux.global_option(TAG).unwrap().as_deref(), Some(ws));
    }
}

#[test]
fn t2_status_and_snapshot_show_only_their_own_e1_in_its_own_folder() {
    let Some(p) = Pair::new() else { return };
    p.start_both();
    for ws in BOTH {
        let rows = p.status(ws);
        assert_eq!(names(&rows), ["E1"], "-w {ws}");
        assert_eq!(row(&rows, "E1")["dir"], p.dir(ws).to_str().unwrap());

        let snap = p.json(ws, &["snapshot", "--json"]);
        assert_eq!(snap["workspace"], ws);
        let agents = snap["agents"].as_array().unwrap();
        assert_eq!(names(agents), ["E1"], "-w {ws}");
        assert_eq!(row(agents, "E1")["dir"], p.dir(ws).to_str().unwrap());

        let header = p.ok(ws, &["status"]);
        assert!(
            header.starts_with(&format!("workspace {ws} (--workspace)\n")),
            "{header}"
        );
    }
    // Each server's E1 pane is its own process, in its own folder.
    let pane = |ws: &str| {
        p.tmux(ws)
            .run(&[
                "display-message",
                "-p",
                "-t",
                "=E1:",
                "#{pane_pid} #{pane_current_path}",
            ])
            .unwrap()
    };
    let (a, b) = (pane("a"), pane("b"));
    assert_ne!(a, b);
    assert!(a.trim_end().ends_with(p.dir("a").to_str().unwrap()), "{a}");
    assert!(b.trim_end().ends_with(p.dir("b").to_str().unwrap()), "{b}");
}

#[test]
fn t3_labels_stay_in_their_workspace_and_never_list_an_agent_in_the_other() {
    let Some(p) = Pair::new() else { return };
    p.start_both();
    p.ok("a", &["label", "E1", "alpha"]);
    p.ok("a", &["label", "E7", "later"]);

    let a = p.status("a");
    assert_eq!(names(&a), ["E1", "E7"]);
    assert_eq!(row(&a, "E7")["state"], "stopped");
    let a = p.json("a", &["snapshot", "--json"]);
    assert_eq!(row(a["agents"].as_array().unwrap(), "E1")["label"], "alpha");

    // L2: a labelled name in `a` is not an agent of `b`. L1: `b`'s E1 has no label.
    let b = p.status("b");
    assert_eq!(names(&b), ["E1"]);
    let b = p.json("b", &["snapshot", "--json"]);
    let agents = b["agents"].as_array().unwrap();
    assert_eq!(names(agents), ["E1"]);
    assert!(row(agents, "E1")["label"].is_null(), "{b}");
    let labels = p.labels("b");
    assert_eq!((labels.get("E1"), labels.get("E7")), (None, None));

    // And the other way: labelling `b`'s E1 leaves `a`'s alone.
    p.ok("b", &["label", "E1", "beta"]);
    assert_eq!(p.labels("a").get("E1"), Some("alpha"));
    assert_eq!(p.labels("b").get("E1"), Some("beta"));
}

#[test]
fn t4_watch_and_events_see_only_their_workspace_and_the_same_question_is_logged_in_each() {
    let Some(p) = Pair::new() else { return };
    p.start_both();
    // `watch` reports transitions, so both must see the agents idle before any question shows.
    let a = Watch::spawn(&p, "a");
    let mut b = Watch::spawn(&p, "b");
    std::thread::sleep(Duration::from_millis(1500));

    p.ask("a");
    let line = format!("E1: waiting asks: {QUESTION}\n");
    assert_eq!(a.wait(Duration::from_secs(15)), line);
    // Three polls of `b`'s watch with `a`'s E1 waiting: it must still be running (L3).
    std::thread::sleep(Duration::from_secs(6));
    assert!(b.running(), "b's watch returned on a's question");
    assert_eq!(p.events("b"), Vec::<serde_json::Value>::new());

    // The same name, kind and text within 60 s: logged in `b` too, not merged with `a`'s (L4).
    p.ask("b");
    assert_eq!(b.wait(Duration::from_secs(15)), line);
    for ws in BOTH {
        let events = p.events(ws);
        assert_eq!(events.len(), 1, "-w {ws}: {events:?}");
        assert_eq!(events[0]["name"], "E1");
        assert_eq!(events[0]["event"], "waiting");
    }
}

#[test]
fn t5_assign_types_into_its_own_e1_and_labels_only_there() {
    let Some(p) = Pair::new() else { return };
    p.start_both();
    let brief = p.path("brief.md");
    fs::write(&brief, "# Issue 12: fix the poll\n\nline two\n").unwrap();
    for ws in BOTH {
        p.idle_session(ws);
    }
    let before = p.tmux("b").capture("E1", 50).unwrap();

    p.ok("a", &["assign", "E1", brief.to_str().unwrap()]);
    wait_for("a's E1 to get the brief", Duration::from_secs(5), || {
        p.received("a").contains("line two")
    });
    assert_eq!(p.received("b"), "");
    assert_eq!(p.tmux("b").capture("E1", 50).unwrap(), before);
    assert_eq!(p.labels("a").get("E1"), Some("Issue 12: fix the poll"));
    assert_eq!(p.labels("b").get("E1"), None);
}

#[test]
fn t6_stop_ends_only_its_own_e1() {
    let Some(p) = Pair::new() else { return };
    p.start_both();
    p.ok("a", &["stop", "E1"]);
    assert!(!p.tmux("a").has_session("E1").unwrap());
    assert!(p.tmux("b").has_session("E1").unwrap(), "b's E1 was stopped");
    assert_eq!(names(&p.status("b")), ["E1"]);
    assert_eq!(names(&p.status("a")), Vec::<&str>::new());
}

#[test]
fn t7_each_view_lives_on_its_own_server_and_its_children_name_their_workspace() {
    let Some(p) = Pair::new() else { return };
    p.start_both();
    let agents = ["E1".to_string()];
    let view = |ws: &str| {
        let child = Child {
            exe: Path::new(BIN),
            workspace: ws,
        };
        views::build_split(&p.tmux(ws), &Selection::MONO, &child, &agents).unwrap();
    };

    view("a");
    assert!(p.tmux("a").has_session(VIEW).unwrap());
    assert!(!p.tmux("b").has_session(VIEW).unwrap(), "a's view on b");
    // `b`'s view does not replace `a`'s (L9): one view per server, so one per workspace.
    view("b");
    for ws in BOTH {
        let tmux = p.tmux(ws);
        assert!(tmux.has_session(VIEW).unwrap());
        let target = format!("={VIEW}:");
        let border = tmux
            .run(&[
                "show-options",
                "-w",
                "-v",
                "-t",
                &target,
                "pane-border-format",
            ])
            .unwrap();
        assert!(
            border.contains(&format!("--workspace {ws} title")),
            "{border}"
        );
        let commands = tmux
            .run(&["list-panes", "-t", &target, "-F", "#{pane_start_command}"])
            .unwrap();
        assert!(
            commands.contains(&format!("--workspace {ws} follow E1")),
            "{commands}"
        );
    }

    // L11: a new tab starts with none of this shell's context, so it is told the workspace.
    let tabs = Tabs::WindowsTerminal {
        wt: "wt.exe".into(),
        distro: "x".into(),
    };
    let child = Child {
        exe: Path::new(BIN),
        workspace: "a",
    };
    let commands = views::tab_commands(&tabs, &child, &agents);
    let argv = &commands[0];
    assert!(
        argv.windows(4)
            .any(|w| w == ["--workspace", "a", "attach", "E1"]),
        "{argv:?}"
    );
}

#[test]
fn t9_a_socket_clash_is_refused_when_made_and_when_a_config_is_edited_by_hand() {
    let Some(p) = Pair::new() else { return };
    p.start_both();

    // Static: a new workspace may not take `a`'s derived socket.
    let args = ["workspace", "new", "c", "--socket", "pitwall-a"];
    let err = expect_err(&args, &p.bare(&args).output().unwrap());
    assert!(err.contains("share the tmux socket"), "{err}");
    assert!(!p.path("config/pitwall/workspaces/c.toml").exists());

    // Runtime: `b`'s config edited to reach `a`'s server is refused by `a`'s tag, for reads and
    // for actions, and `a`'s E1 is untouched.
    let config = p.path("config/pitwall/workspaces/b.toml");
    let text = fs::read_to_string(&config).unwrap();
    fs::write(
        &config,
        format!("[tmux]\nsocket = \"{}\"\n\n{text}", p.socket("a").display()),
    )
    .unwrap();
    for args in [&["status"][..], &["stop", "E1"], &["start", "E2"]] {
        let err = p.err("b", args);
        assert!(
            err.contains("belongs to workspace a, not b"),
            "{args:?}: {err}"
        );
    }
    let a = p.tmux("a");
    assert!(a.has_session("E1").unwrap(), "a's E1 was stopped");
    assert!(!a.has_session("E2").unwrap(), "b started on a's server");
    assert_eq!(a.global_option(TAG).unwrap().as_deref(), Some("a"));
}

#[test]
fn t10_inside_a_pane_the_workspace_is_its_server_with_no_flag() {
    let Some(p) = Pair::new() else { return };
    p.start_both();
    for ws in BOTH {
        // A window beside E1 on `ws`'s server: `$TMUX` there is that server, nothing else says
        // which workspace it is, and two exist, so only the tmux signal can pick.
        let out = p.path(&format!("status-{ws}"));
        let mut line = vec!["env".to_string()];
        for var in UNSET.iter().filter(|v| **v != "TMUX") {
            line.extend(["-u".into(), var.to_string()]);
        }
        line.extend(
            p.env()
                .into_iter()
                .map(|(k, v)| format!("{k}={}", v.display())),
        );
        line.extend([BIN.into(), "status".into()]);
        let mut shell: Vec<String> = line.iter().map(|w| views::shell_quote(w)).collect();
        shell.extend([">".into(), views::shell_quote(&out.to_string_lossy())]);
        let shell = shell.join(" ");
        p.tmux(ws)
            .run(&[
                "new-window",
                "-d",
                "-t",
                "=E1:",
                "-c",
                p.root.to_str().unwrap(),
                &shell,
            ])
            .unwrap();
        wait_for(
            &format!("status in {ws}'s pane"),
            Duration::from_secs(10),
            || fs::read_to_string(&out).is_ok_and(|s| s.contains("E1")),
        );
        let got = fs::read_to_string(&out).unwrap();
        let header = format!("workspace {ws} (tmux socket {})", p.socket(ws).display());
        assert!(got.starts_with(&header), "{got}");
    }
}

#[test]
fn t11_a_marker_pick_is_announced_before_a_change_and_not_on_a_read() {
    let Some(p) = Pair::new() else { return };
    let clone = p.path("clone");
    fs::create_dir(&clone).unwrap();
    p.ok_bare(&["workspace", "use", "b", clone.to_str().unwrap()]);
    let marker = format!(
        "workspace b, picked by marker {}",
        clone.join(".pitwall").display()
    );
    let in_clone = |args: &[&str]| {
        let out = p.bare(args).current_dir(&clone).output().unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stderr).unwrap()
    };

    let said = in_clone(&["start", "E1"]);
    assert!(said.contains(&marker), "{said}");
    assert!(p.tmux("b").has_session("E1").unwrap());

    let said = in_clone(&["status", "--json"]);
    assert!(!said.contains("picked by"), "a read says nothing: {said}");
}
