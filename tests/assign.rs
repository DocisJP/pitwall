//! `pitwall assign` through the real binary, on a private tmux server whose "agents" are
//! stand-ins: `cat` writing what it receives to a file, after asking for bracketed paste or not,
//! with a Claude Code session file that says idle or busy. Nothing is typed without that proof,
//! nor into a pane whose foreground program is a shell.

mod common;

use std::process::{Command, Output};
use std::time::Duration;

use pitwall::labels::Labels;
use pitwall::tmux::Tmux;

struct Fixture {
    tmux: Tmux,
    home: common::Home,
}

/// Asks for bracketed paste, as Claude Code and agy do, runs `then`, then keeps what it is sent.
fn paste_aware(then: &str) -> String {
    format!(r"printf '\033[?2004h'; {then} exec cat > received")
}

fn fixture() -> Option<Fixture> {
    if Command::new("tmux").arg("-V").output().is_err() {
        eprintln!("skipped: tmux is not installed");
        return None;
    }
    let home = common::Home::new();
    let root = home.path();
    std::fs::create_dir_all(root.join("claude/sessions")).unwrap();
    home.write_config(&format!(
        r#"
[kind.claude]
prefix = "E"
dir = "{dir}"
config_dir = "{dir}/claude"
command = "claude -n {{name}}"
busy_mark = "esc to interrupt"
"#,
        dir = root.display(),
    ));
    std::fs::write(
        root.join("brief.md"),
        "# Issue 12: fix the poll\n\nline two\n",
    )
    .unwrap();
    let tmux = home.tmux();
    Some(Fixture { tmux, home })
}

impl Fixture {
    /// A stand-in whose session file says idle.
    fn agent(&self, name: &str, command: &str) {
        self.agent_with(name, command, Some("idle"));
    }

    /// A stand-in with a session file of this status, or none.
    fn agent_with(&self, name: &str, command: &str, status: Option<&str>) {
        self.tmux
            .new_session(name, self.home.path(), &[], command)
            .unwrap();
        if let Some(status) = status {
            self.home.claude_session(&self.tmux, name, status);
        }
        // Let the stand-in print its escape before anything reads the pane.
        std::thread::sleep(Duration::from_millis(300));
    }

    fn pitwall(&self, args: &[&str]) -> Output {
        self.home.pitwall(args).output().unwrap()
    }

    fn brief(&self) -> String {
        self.home
            .path()
            .join("brief.md")
            .to_string_lossy()
            .into_owned()
    }

    fn screen(&self, name: &str) -> String {
        self.tmux
            .run(&["capture-pane", "-p", "-t", &format!("={name}:")])
            .unwrap_or_default()
    }

    fn received(&self) -> String {
        std::fs::read_to_string(self.home.path().join("received")).unwrap_or_default()
    }

    /// Whether this tmux can show the pane's bracketed paste mode: 3.7 added
    /// `#{bracket_paste_flag}`, and an older one expands it to nothing.
    fn shows_paste_mode(&self, name: &str) -> bool {
        let flag = self
            .tmux
            .run(&[
                "display-message",
                "-p",
                "-t",
                &format!("={name}:"),
                "#{bracket_paste_flag}",
            ])
            .unwrap();
        !flag.trim().is_empty()
    }

    fn label(&self, name: &str) -> Option<String> {
        let path = Labels::path(&self.home.state_dir());
        Labels::load(&path).unwrap().get(name).map(str::to_string)
    }
}

fn wait_for(what: &str, mut ok: impl FnMut() -> bool) {
    for _ in 0..50 {
        if ok() {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("timed out waiting for {what}");
}

#[test]
fn an_idle_agent_gets_the_brief_as_one_paste_then_enter_and_a_label() {
    let Some(f) = fixture() else { return };
    f.agent("E1", &paste_aware(""));
    let out = f.pitwall(&["assign", "E1", &f.brief()]);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{err}");
    assert_eq!(
        err.contains("cannot show whether E1's program asked for bracketed paste"),
        !f.shows_paste_mode("E1"),
        "the note shows only where tmux cannot read the mode: {err}"
    );
    // The closing bracket then a newline: Enter came after the whole paste, not inside it.
    wait_for("Enter after the paste", || {
        f.received().contains("line two\n\x1b[201~\n")
    });
    let got = f.received();
    assert!(
        got.starts_with("\x1b[200~# Issue 12: fix the poll\n"),
        "{got:?}"
    );
    assert_eq!(f.label("E1").as_deref(), Some("Issue 12: fix the poll"));
    let buffers = f.tmux.run(&["list-buffers"]).unwrap();
    assert!(!buffers.contains("pitwall-assign"), "{buffers}");
}

#[test]
fn a_given_label_wins_over_the_briefs_first_line() {
    let Some(f) = fixture() else { return };
    f.agent("E1", &paste_aware(""));
    let out = f.pitwall(&["assign", "E1", &f.brief(), "--label", "#12 poll"]);
    assert!(out.status.success());
    assert_eq!(f.label("E1").as_deref(), Some("#12 poll"));
}

#[test]
fn refusals_type_nothing_and_set_no_label() {
    let busy = paste_aware("");
    let question =
        paste_aware(r"printf 'Bash command\n  ls\nDo you want to proceed?\n> 1. Yes\n';");
    let idle = Some("idle");
    // name, stand-in, its session file's status (none: no proof), the refusal.
    let cases: &[(&str, &str, Option<&str>, &str)] = &[
        ("E1", &busy, Some("busy"), "mid turn"),
        (
            "E1",
            &paste_aware(""),
            None,
            "does not prove the agent runs",
        ),
        ("E1", &question, idle, "waits for an approval"),
        ("E1", "copy-mode", idle, "copy mode"),
        ("E2", "", idle, "E2 is not running"),
    ];
    for (name, agent, status, want) in cases {
        let Some(f) = fixture() else { return };
        match *agent {
            "" => {}
            "copy-mode" => {
                f.agent(name, &paste_aware(""));
                f.tmux
                    .run(&["copy-mode", "-t", &format!("={name}:")])
                    .unwrap();
            }
            command => f.agent_with(name, command, *status),
        }
        let out = f.pitwall(&["assign", name, &f.brief()]);
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{agent}: assigned");
        assert!(err.contains(want), "{agent}: {err}");
        assert_eq!(f.received(), "", "{agent}");
        assert_eq!(f.label(name), None, "{agent}");
    }
}

/// tmux 3.7 and later show whether the program asked for bracketed paste, and one that has not is
/// refused: each line would go in as its own Enter. An older tmux cannot show it, so the brief goes
/// in on the proof that the pane runs the idle agent, and the person is told.
#[test]
fn a_program_that_has_not_asked_for_bracketed_paste() {
    let Some(f) = fixture() else { return };
    f.agent("E1", "exec cat > received");
    let out = f.pitwall(&["assign", "E1", &f.brief()]);
    let err = String::from_utf8_lossy(&out.stderr);
    if f.shows_paste_mode("E1") {
        assert!(!out.status.success(), "assigned: {err}");
        assert!(err.contains("has not asked for bracketed paste"), "{err}");
        assert_eq!(f.received(), "");
        assert_eq!(f.label("E1"), None);
    } else {
        assert!(out.status.success(), "{err}");
        assert!(
            err.contains("cannot show whether E1's program asked for bracketed paste"),
            "{err}"
        );
        wait_for("the brief", || f.received().contains("line two"));
        assert!(!f.received().contains("\x1b[200~"), "{:?}", f.received());
        assert_eq!(f.label("E1").as_deref(), Some("Issue 12: fix the poll"));
    }
}

#[test]
fn an_empty_brief_is_refused() {
    let Some(f) = fixture() else { return };
    f.agent("E1", &paste_aware(""));
    let empty = f.home.path().join("empty.md");
    std::fs::write(&empty, "  \n").unwrap();
    let out = f.pitwall(&["assign", "E1", &empty.to_string_lossy()]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("nothing to assign"));
}

#[test]
fn a_question_that_shows_during_the_paste_gets_no_enter() {
    let Some(f) = fixture() else { return };
    f.agent(
        "E1",
        // One exec'd program, so the pane's foreground program is never the shell. The file is
        // flushed by name: mawk's bare `fflush()` flushes only stdout.
        r#"printf '\033[?2004h'; exec awk 'NR == 1 { print "Do you want to proceed?" } { print > "received"; fflush("received") }'"#,
    );
    let out = f.pitwall(&["assign", "E1", &f.brief()]);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    assert!(err.contains("after the paste, Enter not pressed"), "{err}");
    wait_for("the rest of the paste", || {
        f.received().contains("line two")
    });
    // The closing bracket is never followed by Enter, so it never leaves the terminal's line.
    assert!(!f.received().contains("\x1b[201~"), "{:?}", f.received());
    assert_eq!(f.label("E1"), None);
}

/// agy's dialogs are known by their shape, not by a mark, and the busy mark stays under them. The
/// words of this one are no mark's: only the kind can tell it is a question.
#[test]
fn a_dialog_known_by_its_shape_that_opens_during_the_paste_gets_no_enter() {
    let Some(f) = fixture() else { return };
    let root = f.home.path().display();
    f.home.write_config(&format!(
        "[kind.antigravity]\nprefix = \"G\"\ndir = \"{root}\"\ndata_dir = \"{root}/agy\"\n"
    ));
    let dialog = include_str!("fixtures/antigravity/screen-edit-80.txt")
        .replace("Accept this file edit?", "Fetch this page?");
    std::fs::write(f.home.path().join("dialog"), dialog).unwrap();
    // The third line is the brief's last; the closing bracket stays in the terminal's line until
    // an Enter ends it.
    f.agent_with(
        "G1",
        r#"stty -echo; printf '\033[?2004h────\n? for shortcuts\n'; exec awk '{ print > "received"; fflush("received") } NR == 3 { printf "\033[2J\033[H"; while ((getline line < "dialog") > 0) print line; fflush("/dev/stdout") }'"#,
        None,
    );
    wait_for("the idle mark", || {
        f.screen("G1").contains("? for shortcuts")
    });
    let out = f.pitwall(&["assign", "G1", &f.brief()]);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    assert!(
        err.contains("after the paste, Enter not pressed") && err.contains("Fetch this page?"),
        "{err}"
    );
    assert!(f.received().contains("line two"), "{:?}", f.received());
    assert!(!f.received().contains("\x1b[201~"), "{:?}", f.received());
    assert_eq!(f.label("G1"), None);
}

/// The last look before Enter comes after the kind's read of its database, which may take a
/// while. Here `sqlite3` is a stand-in that, once the brief is in, makes agy's stand-in open a
/// dialog and then answers slowly: a check that looked at the screen before the database would
/// press Enter on it. agy's dialogs are seen by its kind's read, one by the approval mark and one
/// only by its shape; another kind's question, which agy's read does not know, only by the marks
/// that `assign` checks last.
#[test]
fn a_dialog_that_opens_during_a_slow_database_read_gets_no_enter() {
    let edit = include_str!("fixtures/antigravity/screen-edit-80.txt")
        .replace("Accept this file edit?", "Fetch this page?");
    let command = include_str!("fixtures/antigravity/screen-command-50.txt");
    let claude = "Do you want to proceed?\n";
    for (dialog, asks) in [
        (edit.as_str(), "Fetch this page?"),
        (command, "Run this command?"),
        (claude, "Do you want to proceed?"),
    ] {
        if Command::new("awk").arg("BEGIN {}").output().is_err() {
            eprintln!("skipped: awk is not installed");
            return;
        }
        let Some(f) = fixture() else { return };
        let root = f.home.path();
        f.home.write_config(&format!(
            "[kind.antigravity]\nprefix = \"G\"\ndir = \"{0}\"\ndata_dir = \"{0}/agy\"\n",
            root.display()
        ));
        std::fs::create_dir_all(root.join("agy")).unwrap();
        // Empty, so that each read runs `sqlite3` on it.
        std::fs::write(root.join("agy/conversation_summaries.db"), "").unwrap();
        std::fs::write(root.join("dialog"), dialog).unwrap();
        let bin = root.join("bin");
        std::fs::create_dir(&bin).unwrap();
        let shim = bin.join("sqlite3");
        std::fs::write(
            &shim,
            format!(
                "#!/bin/sh\nif [ -f '{0}/pasted' ] && [ ! -f '{0}/go' ]; then\n\
                 echo go > '{0}/go'; sleep 1\nfi\nexit 1\n",
                root.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&shim, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        // Idle at its input box. After the brief's last line it says so, waits for `go`, and
        // only then draws the dialog.
        f.agent_with(
            "G1",
            r#"stty -echo; printf '\033[?2004h────\n? for shortcuts\n'; exec awk '{ print > "received"; fflush("received") } NR == 3 { print "" > "pasted"; close("pasted"); print "(pasted)"; fflush("/dev/stdout"); while ((getline x < "go") <= 0) { close("go"); system("sleep 0.05") } printf "\033[2J\033[H"; while ((getline line < "dialog") > 0) print line; fflush("/dev/stdout") }'"#,
            None,
        );
        wait_for("the idle mark", || {
            f.screen("G1").contains("? for shortcuts")
        });
        let path = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let out = f
            .home
            .pitwall(&["assign", "G1", &f.brief()])
            .env("PATH", path)
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{asks}: assigned");
        assert!(
            err.contains("after the paste, Enter not pressed") && err.contains(asks),
            "{err}"
        );
        assert!(root.join("go").exists(), "the slow read never ran");
        assert!(f.received().contains("line two"), "{:?}", f.received());
        assert!(!f.received().contains("\x1b[201~"), "{:?}", f.received());
        assert_eq!(f.label("G1"), None);
    }
}

#[test]
fn a_brief_with_an_escape_is_refused_before_anything_is_typed() {
    let Some(f) = fixture() else { return };
    f.agent("E1", &paste_aware(""));
    let evil = f.home.path().join("evil.md");
    std::fs::write(&evil, "fix the poll\n\x1b[201~\r\n").unwrap();
    let out = f.pitwall(&["assign", "E1", &evil.to_string_lossy()]);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    assert!(err.contains("control character (0x1b) on line 2"), "{err}");
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(f.received(), "");
    assert_eq!(f.label("E1"), None);
}

/// Shells that take a bracketed paste: `sh` asked for it, `zsh` asks on its own.
fn shell_stand_ins() -> Vec<(&'static str, &'static str)> {
    let mut shells = vec![("sh", r"printf '\033[?2004h'; exec sh -i")];
    if Command::new("zsh").arg("-fc").arg(":").output().is_ok() {
        shells.push(("zsh", "exec zsh -f -i"));
    }
    shells
}

/// A brief that leaves a file behind if a shell ever runs it.
fn shell_brief(f: &Fixture) -> String {
    let path = f.home.path().join("shell-brief.md");
    std::fs::write(&path, "touch typed-by-assign\n").unwrap();
    path.to_string_lossy().into_owned()
}

#[test]
fn assign_requires_proof_the_pane_runs_an_agent() {
    for (shell, command) in shell_stand_ins() {
        let Some(f) = fixture() else { return };
        // Even with a session file that says idle, a shell in the foreground is refused.
        f.agent("E1", command);
        let out = f.pitwall(&["assign", "E1", &shell_brief(&f)]);
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{shell}: assigned");
        assert!(err.contains("runs the shell"), "{shell}: {err}");
        assert!(err.contains("not assigned"), "{shell}: {err}");
        std::thread::sleep(Duration::from_millis(300));
        assert!(!f.screen("E1").contains("typed-by-assign"), "{shell}");
        assert!(!f.home.path().join("typed-by-assign").exists(), "{shell}");
        assert_eq!(f.label("E1"), None, "{shell}");
    }
}

#[test]
fn clear_requires_proof_the_pane_runs_an_agent() {
    for (shell, command) in shell_stand_ins() {
        let Some(f) = fixture() else { return };
        f.agent("E1", command);
        let out = f.pitwall(&["clear", "E1"]);
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{shell}: cleared");
        assert!(err.contains("runs the shell"), "{shell}: {err}");
        assert!(err.contains("not cleared"), "{shell}: {err}");
        std::thread::sleep(Duration::from_millis(300));
        assert!(!f.screen("E1").contains("/clear"), "{shell}");
    }
}

/// A shell that an agent left behind, with a helper of the agent still alive in the shell's own
/// group: the helper is no reason to type there. `exec sh -i` is the shell at its prompt, and the
/// idle mark of the old agent is still on screen.
const SHELL_WITH_A_HELPER: &str = r"printf '\033[?2004h'; sleep 600 & exec /bin/sh -i";

#[test]
fn clear_refuses_a_shell_with_a_helper_left_alive() {
    let Some(f) = fixture() else { return };
    f.agent("E1", SHELL_WITH_A_HELPER);
    let out = f.pitwall(&["clear", "E1"]);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "cleared");
    assert!(err.contains("runs the shell"), "{err}");
    std::thread::sleep(Duration::from_millis(300));
    assert!(!f.screen("E1").contains("/clear"));
}

#[test]
fn assign_refuses_a_shell_with_a_helper_left_alive() {
    let Some(f) = fixture() else { return };
    f.agent("E1", SHELL_WITH_A_HELPER);
    let out = f.pitwall(&["assign", "E1", &shell_brief(&f)]);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "assigned");
    assert!(err.contains("runs the shell"), "{err}");
    std::thread::sleep(Duration::from_millis(300));
    assert!(!f.screen("E1").contains("typed-by-assign"));
    assert!(!f.home.path().join("typed-by-assign").exists());
}

/// A stand-in for Claude Code, as a program on disk: it records its own session file, named by its
/// own pid as Claude's is, then keeps what it is sent.
fn claude_stand_in(f: &Fixture) -> String {
    use std::os::unix::fs::PermissionsExt;
    let root = f.home.path();
    let path = root.join("claude-stand-in");
    std::fs::write(
        &path,
        format!(
            "#!/bin/sh\nprintf '\\033[?2004h'\nprintf '{{\"pid\":%s,\"sessionId\":\
             \"00000000-0000-4000-8000-000000000001\",\"cwd\":\"{root}\",\"status\":\"idle\"}}' \
             $$ > {root}/claude/sessions/$$.json\nexec cat > received\n",
            root = root.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path.to_string_lossy().into_owned()
}

/// Makes `dash` the shell tmux runs commands with, as on Debian. The server exists once a session
/// does, and the setting reaches the panes made from then on.
fn use_dash(f: &Fixture) -> bool {
    if !std::path::Path::new("/bin/dash").exists() {
        eprintln!("skipped: dash is not installed");
        return false;
    }
    f.tmux.hold_session("E0", f.home.path(), &[]).unwrap();
    f.tmux
        .run(&["set-option", "-g", "default-shell", "/bin/dash"])
        .unwrap();
    true
}

/// Under dash a simple command replaces the shell (`exec` is put before it): the pane's process is
/// the agent's, so the session file named by the agent's own pid is the pane's, and the pane no
/// longer shows `sh`.
#[test]
fn a_simple_command_under_dash_is_the_agent_and_keeps_the_panes_pid() {
    let Some(f) = fixture() else { return };
    if !use_dash(&f) {
        return;
    }
    let stand_in = claude_stand_in(&f);
    f.tmux
        .new_session("E1", f.home.path(), &[], &stand_in)
        .unwrap();
    std::thread::sleep(Duration::from_millis(500));
    // Some dash versions replace themselves with a last command on their own, others do not:
    // what pitwall controls is what it hands to tmux.
    let started = f.tmux.pane_format("E1", "#{pane_start_command}").unwrap();
    assert_eq!(started.trim_matches('"'), format!("exec {stand_in}"));
    let command = f.tmux.pane_format("E1", "#{pane_current_command}").unwrap();
    assert!(pitwall::kinds::shell_of(&command).is_none(), "{command}");
    let pid = f
        .tmux
        .list_panes()
        .unwrap()
        .into_iter()
        .find(|p| p.session == "E1")
        .unwrap()
        .pid;
    assert!(
        f.home
            .path()
            .join(format!("claude/sessions/{pid}.json"))
            .exists()
    );
    let out = f.pitwall(&["clear", "E1"]);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{err}");
    wait_for("the clear", || f.received().contains("/clear"));
}

/// A command that is not simple is left as it is, and under dash it stays a shell: refused, and the
/// message says to put `exec` before the agent.
#[test]
fn a_command_that_is_not_simple_stays_a_shell_under_dash_and_is_refused() {
    let Some(f) = fixture() else { return };
    if !use_dash(&f) {
        return;
    }
    let stand_in = claude_stand_in(&f);
    f.tmux
        .new_session("E1", f.home.path(), &[], &format!("{stand_in}; :"))
        .unwrap();
    std::thread::sleep(Duration::from_millis(500));
    let started = f.tmux.pane_format("E1", "#{pane_start_command}").unwrap();
    assert_eq!(
        started.trim_matches('"'),
        format!("{stand_in}; :"),
        "no exec before a command that is not simple"
    );
    let command = f.tmux.pane_format("E1", "#{pane_current_command}").unwrap();
    assert!(pitwall::kinds::shell_of(&command).is_some(), "{command}");
    let out = f.pitwall(&["clear", "E1"]);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "cleared");
    assert!(err.contains("runs the shell"), "{err}");
    assert!(err.contains("put `exec` before the agent"), "{err}");
}

#[test]
fn clear_without_a_session_file_types_nothing() {
    let Some(f) = fixture() else { return };
    f.agent_with("E1", &paste_aware(""), None);
    let out = f.pitwall(&["clear", "E1"]);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    assert!(err.contains("does not prove the agent runs"), "{err}");
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(f.received(), "");
}
