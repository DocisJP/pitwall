//! The generic kind through the real binary: agents set up from config alone, on a private tmux
//! server, whose programs are stand-ins. Two kinds of stand-in: one shows whatever a test appends
//! to a file, one keeps what it is sent and shows its prompt again.

mod common;

use std::fs;
use std::io::Write;
use std::process::{Command, Output};
use std::time::Duration;

use pitwall::labels::Labels;
use pitwall::tmux::Tmux;
use serde_json::Value;

/// Shows the file `screen` as it grows.
const SHOWS: &str = "exec tail -f screen";
/// Asks for bracketed paste, shows its prompt, and again after each line, which it keeps. Flushed
/// by name: mawk's bare `fflush()` flushes only stdout.
const LISTENS: &str = r#"printf '\033[?2004h> \n'; exec awk '{ print > "received"; fflush("received"); print "> "; fflush() }'"#;
const MARKS: &str = r#"
busy_marks = ["Waiting for"]
idle_marks = ["> "]
question_marks = ["(Y)es/(N)o"]
"#;

struct Fixture {
    tmux: Tmux,
    home: common::Home,
}

/// One `generic.repl` table, prefix `R`, that runs `command`, with `rest` as its other keys.
fn fixture(command: &str, rest: &str) -> Option<Fixture> {
    if Command::new("tmux").arg("-V").output().is_err() {
        eprintln!("skipped: tmux is not installed");
        return None;
    }
    let home = common::Home::new();
    home.write_config(&format!(
        "[kind.generic.repl]\nprefix = \"R\"\ndir = \"{}\"\ncommand = '''{command}'''\n{rest}\n",
        home.path().display()
    ));
    fs::write(home.path().join("screen"), "").unwrap();
    fs::write(home.path().join("brief.md"), "# Fix the poll\n\nline two\n").unwrap();
    let tmux = home.tmux();
    Some(Fixture { tmux, home })
}

impl Fixture {
    fn pitwall(&self, args: &[&str]) -> Output {
        self.home.pitwall(args).output().unwrap()
    }

    /// Stdout of a run that must succeed.
    fn ok(&self, args: &[&str]) -> String {
        let out = self.pitwall(args);
        assert!(out.status.success(), "{args:?}: {}", text(&out.stderr));
        text(&out.stdout)
    }

    /// Stderr of a run that must fail.
    fn refused(&self, args: &[&str]) -> String {
        let out = self.pitwall(args);
        assert!(!out.status.success(), "{args:?}: {}", text(&out.stdout));
        text(&out.stderr)
    }

    /// `up generic.repl 1`, once the stand-in runs in its pane.
    fn up(&self, program: &str) {
        assert_eq!(self.ok(&["up", "generic.repl", "1"]), "R1 started\n");
        common::wait_for_command(&self.tmux, "R1", program);
    }

    fn show(&self, line: &str) {
        let mut f = fs::OpenOptions::new()
            .append(true)
            .open(self.home.path().join("screen"))
            .unwrap();
        writeln!(f, "{line}").unwrap();
        wait_for(line, || {
            self.tmux.capture("R1", 60).unwrap().contains(line.trim())
        });
    }

    /// R1's row as `status --json` prints it.
    fn row(&self) -> Value {
        let rows: Value = serde_json::from_str(&self.ok(&["status", "--json", "R1"])).unwrap();
        rows.as_array()
            .map_or_else(|| rows["agents"][0].clone(), |r| r[0].clone())
    }

    fn received(&self) -> String {
        fs::read_to_string(self.home.path().join("received")).unwrap_or_default()
    }

    fn brief(&self) -> String {
        self.home.path().join("brief.md").to_string_lossy().into()
    }

    fn label(&self) -> Option<String> {
        let path = Labels::path(&self.home.state_dir());
        Labels::load(&path).unwrap().get("R1").map(str::to_string)
    }

    fn start_command(&self) -> String {
        self.tmux
            .pane_format("R1", "#{pane_start_command}")
            .unwrap()
    }
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

fn wait_for(what: &str, mut ok: impl FnMut() -> bool) {
    for _ in 0..100 {
        if ok() {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("timed out waiting for {what}");
}

#[test]
fn each_mark_on_screen_gives_its_state() {
    let Some(f) = fixture(SHOWS, MARKS) else {
        return;
    };
    f.up("tail");
    let steps = [
        ("starting", "unknown", Some("no configured mark on screen")),
        ("Waiting for the model", "working", None),
        // The busy mark is still among the last lines: it wins over the prompt below it.
        ("> ", "working", None),
        ("one\ntwo\n> ", "idle", None),
        ("Run ls? (Y)es/(N)o", "waiting", None),
    ];
    for (line, state, reason) in steps {
        f.show(line);
        let row = f.row();
        assert_eq!(row["state"], state, "{line:?}: {row}");
        assert_eq!(row["reason"].as_str(), reason, "{line:?}: {row}");
        assert_eq!(row["kind"], "generic.repl");
        assert_eq!(row["source"], "screen");
    }
    assert_eq!(f.row()["note"], "asks: (Y)es/(N)o");
}

#[test]
fn an_agent_from_config_alone_starts_takes_a_brief_clears_and_stops() {
    let Some(f) = fixture(LISTENS, &format!("{MARKS}clear = \"/reset\"")) else {
        return;
    };
    f.up("awk");
    wait_for("the prompt", || f.row()["state"] == "idle");
    f.ok(&["assign", "R1", &f.brief()]);
    wait_for("Enter after the paste", || {
        f.received().contains("line two\n\x1b[201~\n")
    });
    let got = f.received();
    assert!(got.starts_with("\x1b[200~# Fix the poll\n"), "{got:?}");
    assert_eq!(f.label().as_deref(), Some("Fix the poll"));

    // The configured line is typed, and what pitwall says it typed is that line.
    wait_for("the prompt", || f.row()["state"] == "idle");
    assert_eq!(f.ok(&["clear", "R1"]), "R1: /reset typed\n");
    wait_for("the clear", || f.received().ends_with("\n/reset\n"));

    assert_eq!(f.ok(&["stop", "R1"]), "R1 stopped\n");
    assert!(!f.tmux.has_session("R1").unwrap_or(false));
}

#[test]
fn nothing_is_typed_without_idle_marks_or_with_a_question_open_or_mid_turn() {
    let unmarked = MARKS.replace("idle_marks = [\"> \"]", "");
    let shows = |line: &str| LISTENS.replace("> \\n'", &format!("> \\n{line}\\n'"));
    let cases = [
        (
            LISTENS.to_owned(),
            unmarked.as_str(),
            "no idle_marks configured in kind.generic.repl",
        ),
        (shows("Run ls? (Y)es/(N)o"), MARKS, "waits for an approval"),
        (shows("Waiting for the model"), MARKS, "is mid turn"),
        (shows("1\\n2\\n3"), MARKS, "no configured mark on screen"),
    ];
    for (command, marks, want) in cases {
        let Some(f) = fixture(&command, &format!("{marks}clear = \"/reset\"")) else {
            return;
        };
        f.up("awk");
        wait_for("the screen", || {
            f.tmux.capture("R1", 60).unwrap().contains('>')
        });
        for args in [&["assign", "R1", &f.brief()][..], &["clear", "R1"]] {
            let err = f.refused(args);
            assert!(err.contains(want), "{args:?}: {err}");
        }
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(f.received(), "", "{want}");
        assert_eq!(f.label(), None, "{want}");
    }
}

#[test]
fn a_question_that_shows_during_the_paste_gets_no_enter() {
    let asks = LISTENS.replace(
        "{ print >",
        "NR == 1 { print \"Run ls? (Y)es/(N)o\" } { print >",
    );
    let Some(f) = fixture(&asks, MARKS) else {
        return;
    };
    f.up("awk");
    wait_for("the prompt", || f.row()["state"] == "idle");
    let err = f.refused(&["assign", "R1", &f.brief()]);
    assert!(err.contains("after the paste, Enter not pressed"), "{err}");
    wait_for("the paste", || f.received().contains("line two"));
    // Enter would have ended the line the closing bracket is on.
    assert!(!f.received().contains("\x1b[201~"), "{:?}", f.received());
    assert_eq!(f.label(), None);
}

#[test]
fn a_table_without_a_clear_says_so_and_types_nothing() {
    let Some(f) = fixture(LISTENS, MARKS) else {
        return;
    };
    f.up("awk");
    wait_for("the prompt", || f.row()["state"] == "idle");
    let err = f.refused(&["clear", "R1"]);
    assert!(err.contains("kind.generic.repl has no `clear`"), "{err}");
    assert!(err.contains("pitwall restart R1"), "{err}");
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(f.received(), "");
}

/// Where tmux's shell is dash, `exec` before the agent makes the pane the agent's and `assign`
/// types into it. Without it the pane is a shell, refused with the way out. `; :` keeps every dash
/// in front of the agent: some replace themselves with a lone command.
#[test]
fn under_dash_a_command_needs_exec_and_the_refusal_says_so() {
    use std::os::unix::fs::PermissionsExt;
    if !std::path::Path::new("/bin/dash").exists() {
        eprintln!("skipped: dash is not installed");
        return;
    }
    for (command, works) in [
        ("exec ./repl-stand-in", true),
        ("./repl-stand-in; :", false),
    ] {
        let Some(f) = fixture(command, MARKS) else {
            return;
        };
        let program = f.home.path().join("repl-stand-in");
        fs::write(&program, format!("#!/bin/sh\n{LISTENS}\n")).unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        let up = f
            .home
            .pitwall(&["up", "generic.repl", "1"])
            .env("SHELL", "/bin/dash")
            .output()
            .unwrap();
        assert!(up.status.success(), "{}", text(&up.stderr));
        assert_eq!(f.start_command().trim_matches('"'), command);
        wait_for("the prompt", || f.row()["state"] == "idle");
        if works {
            f.ok(&["assign", "R1", &f.brief()]);
            wait_for("the brief", || f.received().contains("Fix the poll"));
        } else {
            let err = f.refused(&["assign", "R1", &f.brief()]);
            assert!(err.contains("runs the shell"), "{err}");
            assert!(err.contains("put `exec` before it"), "{err}");
            assert_eq!(f.received(), "");
        }
    }
}

#[test]
fn text_on_screen_is_never_a_last_message() {
    let Some(f) = fixture(SHOWS, MARKS) else {
        return;
    };
    f.up("tail");
    f.show("terminado #12\n> ");
    let row = f.row();
    assert_eq!(row["state"], "idle", "{row}");
    for unknown in ["last", "cost", "session_id", "model"] {
        assert!(row[unknown].is_null(), "{unknown}: {row}");
    }
}

#[test]
fn the_model_goes_into_the_command_and_survives_a_restart() {
    let command = "exec tail -f screen {model}";
    let Some(f) = fixture(command, &format!("model = \"base\"\n{MARKS}")) else {
        return;
    };
    let err = f.refused(&["start", "R1", "--model", "x; touch pwned"]);
    assert!(err.contains("may hold only letters"), "{err}");
    assert!(!f.tmux.has_session("R1").unwrap_or(false));
    let err = f.refused(&["start", "R1", "--effort", "high"]);
    assert!(
        err.contains("--effort is not offered for generic.repl"),
        "{err}"
    );

    f.ok(&["start", "R1", "--model", "acme/m:2"]);
    assert!(f.start_command().contains("screen acme/m:2"));
    assert_eq!(f.row()["model"], "acme/m:2");
    f.ok(&["restart", "R1"]);
    assert!(f.start_command().contains("screen acme/m:2"));
    assert_eq!(f.row()["model"], "acme/m:2");
}

#[test]
fn a_model_the_command_has_no_place_for_is_refused() {
    let Some(f) = fixture(SHOWS, MARKS) else {
        return;
    };
    let err = f.refused(&["start", "R1", "--model", "m"]);
    assert!(
        err.contains("{model} in kind.generic.repl.command"),
        "{err}"
    );
    assert!(!f.tmux.has_session("R1").unwrap_or(false));
}

#[test]
fn up_takes_the_tables_name_and_lists_them_when_it_is_wrong() {
    let Some(f) = fixture(SHOWS, MARKS) else {
        return;
    };
    let err = f.refused(&["up", "generic", "1"]);
    assert!(err.contains("which has: generic.repl"), "{err}");
}

#[test]
fn a_copied_config_gets_the_home_folder_written_out_in_every_table() {
    let home = common::Home::new();
    let from = home.path().join("old.toml");
    let table = |name: &str, prefix: &str| {
        format!(
            "[kind.generic.{name}]\nprefix = \"{prefix}\"\ndir = \"~/work/{name}\"\n\
             command = \"repl\"\nenv = {{ dir = \"~/kept\" }}\n"
        )
    };
    fs::write(&from, table("one", "R") + &table("two", "S")).unwrap();
    let out = home
        .pitwall(&["workspace", "new", "b", "--from", &from.to_string_lossy()])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    let copy = fs::read_to_string(home.config_path().with_file_name("b.toml")).unwrap();
    for name in ["one", "two"] {
        let dir = home.path().join("home/work").join(name);
        assert!(
            copy.contains(&format!("dir = \"{}\"", dir.display())),
            "{copy}"
        );
    }
    assert_eq!(copy.matches("~/kept").count(), 2, "{copy}");
}
