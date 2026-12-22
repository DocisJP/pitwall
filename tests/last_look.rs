//! The last look before Enter, for every kind, through the real binary on a private tmux server.
//! The agents are one stand-in that draws whole screens from files, so a test says what is on
//! screen before the paste, after it, and when a dialog opens.

mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;

use pitwall::tmux::Tmux;

/// Draws `idle`; once it has the whole paste, or a line that clears, runs `on_paste` and draws
/// `after`; once `go` exists, draws `dialog`, and becomes a shell if `ends_in_a_shell` exists. Keeps every byte it is sent in `received`.
const AGENT: &str = r#"
use strict;
$| = 1;
system 'stty', 'raw', '-echo';
sub draw { open my $f, '<', shift or return; local $/; print <$f>; }
sub mark { open my $f, '>', shift; }
my ($got, $pasted, $drawn) = ('', 0, 0);
draw 'idle';
while (1) {
    my $ready = '';
    vec($ready, 0, 1) = 1;
    if (select($ready, undef, undef, 0.03)) {
        sysread(STDIN, my $bytes, 65536) or exit;
        $got .= $bytes;
        open my $f, '>', 'received';
        print $f $got;
        close $f;
        if (!$pasted && $got =~ /\e\[201~|\/clear/) {
            $pasted = 1;
            system 'sh', 'on_paste' if -e 'on_paste';
            draw 'after';
            mark 'pasted';
        }
    }
    if (!$drawn && -e 'go') {
        $drawn = 1;
        draw 'dialog';
        exec 'sh', '-c', ': > drawn; read x' if -e 'ends_in_a_shell';
        mark 'drawn';
    }
}
"#;

const TITLE: &str = "01a00000-1111-7222-8333-44444... | gpt-6.1-sol";
const AGY_STATUS: &str = "                                        auto · Model Seven · medium";
const AGY_EDIT: &str = include_str!("fixtures/antigravity/screen-edit-80.txt");

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Claude,
    Antigravity,
    Codex,
    Opencode,
    Generic,
}
use Kind::{Antigravity, Claude, Codex, Generic, Opencode};

const ALL: [Kind; 5] = [Claude, Antigravity, Codex, Opencode, Generic];

/// `rows` on a screen of their own, then the cursor at `y`, `x`, from 1.
fn screen(rows: &str, (y, x): (usize, usize)) -> String {
    let rows = rows.trim_end_matches('\n').replace('\n', "\r\n");
    format!("\x1b[2J\x1b[H{rows}\x1b[{y};{x}H")
}

fn codex_title(run: &str) -> String {
    format!("\x1b]2;{run} | {TITLE}\x07")
}

/// The kind's input box with `rows` in it. The rows stand as each tool draws them.
fn boxed(kind: Kind, rows: &[&str]) -> String {
    let rule = "─".repeat(80);
    let (n, text) = (rows.len(), rows.join("\n  "));
    match kind {
        Antigravity => screen(
            &format!("{rule}\n> {text}\n{rule}\n{AGY_STATUS}"),
            (n + 1, 9),
        ),
        Codex => screen(
            &format!("{rule}\n› {text}\n{rule}\n  gpt-6.1-sol high · ~/work/acme"),
            (n + 1, 9),
        ),
        Opencode => screen(
            &format!(
                "  ┃\n  ┃  {}\n  ┃\n  ┃  Build\n  ╹▀▀▀▀\n   ~/work/acme  ctrl+p commands",
                rows.join("\n  ┃  ")
            ),
            (n + 1, 9),
        ),
        Claude | Generic => screen(&text, (n, 9)),
    }
}

fn idle(kind: Kind) -> String {
    let paste = "\x1b[?2004h";
    match kind {
        Claude => format!("{paste}> \r\n"),
        Generic => format!("{paste}ready> "),
        Antigravity => format!(
            "{paste}{}",
            boxed(kind, &[""]).replace(AGY_STATUS, "? for shortcuts")
        ),
        Opencode => format!(
            "{paste}{}",
            boxed(kind, &["Ask anything… \"Fix broken tests\""])
        ),
        Codex => {
            let title = codex_title("Ready");
            let empty = boxed(kind, &["Ask Codex to do anything"]);
            format!("{paste}{title}{empty}\x1b[2;3H")
        }
    }
}

struct Fixture {
    kind: Kind,
    tmux: Tmux,
    home: common::Home,
}

fn fixture(kind: Kind) -> Option<Fixture> {
    for (tool, arg) in [("tmux", "-V"), ("perl", "-v"), ("sqlite3", "-version")] {
        if Command::new(tool).arg(arg).output().is_err() {
            eprintln!("skipped: {tool} is not installed");
            return None;
        }
    }
    let home = common::Home::new();
    let root = home.path().display();
    let run = format!("exec perl {root}/agent.pl");
    let (table, rest) = match kind {
        Claude => (
            "claude",
            format!(
                "config_dir = \"{root}/claude\"\ncommand = \"{run} {{name}}\"\nbusy_mark = \"esc to interrupt\""
            ),
        ),
        Antigravity => (
            "antigravity",
            format!("data_dir = \"{root}/agy\"\ncommand = \"{run} {{model}}\""),
        ),
        Codex => (
            "codex",
            format!("home = \"{root}\"\ncommand = \"{run} --no-daemon -c tui.terminal_title=x\""),
        ),
        Opencode => (
            "opencode",
            format!("data_dir = \"{root}\"\ncommand = \"{run} {{session}}\""),
        ),
        Generic => (
            "generic.repl",
            format!("command = \"{run}\"\nidle_marks = [\"ready>\"]\nclear = \"/clear\""),
        ),
    };
    home.write_config(&format!(
        "[kind.{table}]\nprefix = \"X\"\ndir = \"{root}\"\n{rest}\n"
    ));
    let tmux = home.tmux();
    let f = Fixture { kind, tmux, home };
    f.put("agent.pl", AGENT);
    f.put("brief.md", "# Fix the poll\n\nline two\n");
    f.put("idle", &idle(kind));
    f.put("after", &boxed(kind, &["# Fix the poll", "", "line two"]));
    Some(f)
}

impl Fixture {
    fn file(&self, name: &str) -> PathBuf {
        self.home.path().join(name)
    }

    fn put(&self, name: &str, text: &str) {
        fs::write(self.file(name), text).unwrap();
    }

    /// Writes a program found first on the `PATH` in `bin`, and gives its path.
    fn program(&self, name: &str, text: &str) -> PathBuf {
        fs::create_dir_all(self.file("bin")).unwrap();
        let path = self.file("bin").join(name);
        fs::write(&path, text).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    /// Starts X1 and waits until it is idle.
    fn start(&self) {
        if self.kind == Opencode {
            let mut child = Command::new("sqlite3")
                .arg(self.file("opencode.db"))
                .stdin(Stdio::piped())
                .spawn()
                .unwrap();
            let schema = include_bytes!("fixtures/opencode/schema.sql");
            std::io::Write::write_all(&mut child.stdin.take().unwrap(), schema).unwrap();
            assert!(child.wait().unwrap().success());
        }
        let (ok, text) = self.run(&["start", "X1"]);
        assert!(ok, "{text}");
        common::wait_for_command(&self.tmux, "X1", "perl");
        if self.kind == Claude {
            self.home.claude_session(&self.tmux, "X1", "idle");
        }
        self.wait_for("the idle screen", || self.state() == "idle");
    }

    fn state(&self) -> String {
        let out = self.home.pitwall(&["status", "--json", "X1"]).output();
        let v: serde_json::Value = serde_json::from_slice(&out.unwrap().stdout).unwrap();
        let row = v.get(0).unwrap_or_else(|| &v["agents"][0]);
        row["state"].as_str().unwrap().to_owned()
    }

    fn wait_for(&self, what: &str, mut ok: impl FnMut() -> bool) {
        for _ in 0..100 {
            if ok() {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let shown = self.tmux.capture("X1", 60).unwrap_or_default();
        panic!("{:?}: timed out waiting for {what}:\n{shown}", self.kind);
    }

    fn run(&self, args: &[&str]) -> (bool, String) {
        Self::output(&mut self.home.pitwall(args))
    }

    fn output(command: &mut Command) -> (bool, String) {
        let out = command.output().unwrap();
        let text = [out.stdout, out.stderr].concat();
        (out.status.success(), String::from_utf8(text).unwrap())
    }

    fn assign(&self) -> Command {
        self.home
            .pitwall(&["assign", "X1", self.file("brief.md").to_str().unwrap()])
    }

    /// Runs `command` on a tmux whose first look at the pane after the text is in takes so long
    /// that the dialog opens meanwhile.
    fn on_a_slow_tmux(&self, mut command: Command) -> (bool, String) {
        let real = Self::output(Command::new("sh").args(["-c", "command -v tmux"])).1;
        let slow = self.program(
            "slow-tmux",
            &format!(
                "#!/bin/sh\ncase \"$*\" in\n\
                 *paste-buffer*|*send-keys*-l*) : > '{0}/typed';;\n\
                 *pane_in_mode*) if [ -e '{0}/typed' ] && [ ! -e '{0}/go' ]; then\n\
                 while [ ! -e '{0}/pasted' ]; do sleep 0.05; done\n: > '{0}/go'\n\
                 while [ ! -e '{0}/drawn' ]; do sleep 0.05; done\nsleep 0.2\nfi;;\nesac\n\
                 exec {1} \"$@\"\n",
                self.home.path().display(),
                real.trim()
            ),
        );
        let out = Self::output(command.env("PITWALL_TMUX", slow));
        assert!(
            self.file("drawn").exists(),
            "{:?}: no dialog: {}",
            self.kind,
            out.1
        );
        out
    }

    fn received(&self) -> String {
        fs::read_to_string(self.file("received")).unwrap_or_default()
    }

    /// The text went in and no Enter after it.
    fn got_no_enter(&self, text_ends: &str) {
        std::thread::sleep(Duration::from_millis(200));
        let got = self.received();
        assert!(got.ends_with(text_ends), "{:?}: {got:?}", self.kind);
    }
}

const PASTE_END: &str = "\x1b[201~";

#[test]
fn an_idle_agent_of_every_kind_gets_the_brief_and_enter() {
    for kind in ALL {
        let Some(f) = fixture(kind) else { return };
        f.start();
        let (ok, text) = Fixture::output(&mut f.assign());
        assert!(ok, "{kind:?}: {text}");
        f.wait_for("Enter", || f.received().ends_with("\x1b[201~\r"));
    }
}

/// Each tool as it shows a long paste: opencode counts its lines, a box scrolls inside its frame,
/// and what draws no frame fills the pane.
#[test]
fn a_brief_taller_than_the_pane_gets_enter_too() {
    for kind in ALL {
        let Some(f) = fixture(kind) else { return };
        let brief: Vec<String> = (1..=60).map(|i| format!("step {i} of the brief")).collect();
        f.put("brief.md", &brief.join("\n"));
        let shown: Vec<&str> = match kind {
            Opencode => vec!["[Pasted ~60 lines]"],
            Codex => brief[42..].iter().map(String::as_str).collect(),
            // agy's upper rule scrolls out of sight.
            _ => brief[20..].iter().map(String::as_str).collect(),
        };
        f.put("after", &boxed(kind, &shown));
        f.start();
        let (ok, text) = Fixture::output(&mut f.assign());
        assert!(ok, "{kind:?}: {text}");
        f.wait_for("Enter", || f.received().ends_with("\x1b[201~\r"));
        assert!(f.received().contains("step 60"), "{kind:?}");
    }
}

/// None of these has a mark's words: agy's is known by its shape and Codex's by the title.
/// opencode's takes the place of the input box, with the same border.
fn unmarked_dialogs() -> [(Kind, String, &'static str); 3] {
    [
        (
            Antigravity,
            screen(
                &AGY_EDIT.replace("Accept this file edit?", "Fetch this page?"),
                (1, 1),
            ),
            "Fetch this page?",
        ),
        (
            Codex,
            codex_title("[ ! ] Action Required"),
            "asks for an approval",
        ),
        (
            Opencode,
            screen(
                "  ┃  △ Reject permission\n  ┃\n  ┃  enter confirm  esc cancel",
                (2, 6),
            ),
            "input box is not on screen",
        ),
    ]
}

#[test]
fn a_dialog_that_opens_during_a_slow_tmux_call_gets_no_enter() {
    for (kind, dialog, why) in unmarked_dialogs() {
        let Some(f) = fixture(kind) else { return };
        f.put("dialog", &dialog);
        f.start();
        let (ok, text) = f.on_a_slow_tmux(f.assign());
        assert!(
            !ok && text.contains("Enter not pressed") && text.contains(why),
            "{kind:?}: {text}"
        );
        f.got_no_enter(PASTE_END);
    }
}

/// In a pane shorter than the dialog, as in a split view, its question is above the visible rows.
#[test]
fn a_dialog_taller_than_the_pane_gets_no_enter() {
    let Some(f) = fixture(Claude) else { return };
    let options = "  an option\n".repeat(10);
    f.put(
        "dialog",
        &screen(&format!("Do you want to proceed?\n{options}"), (8, 1)),
    );
    f.start();
    f.tmux
        .run(&["resize-window", "-t", "=X1:", "-x", "80", "-y", "8"])
        .unwrap();
    let (ok, text) = f.on_a_slow_tmux(f.assign());
    assert!(!ok && text.contains("Do you want to proceed?"), "{text}");
    f.got_no_enter(PASTE_END);
}

/// The shell would run the brief.
#[test]
fn an_agent_that_ends_in_a_shell_during_a_slow_tmux_call_gets_no_enter() {
    let Some(f) = fixture(Claude) else { return };
    f.put("ends_in_a_shell", "");
    f.start();
    let (ok, text) = f.on_a_slow_tmux(f.assign());
    assert!(!ok && text.contains("runs the shell"), "{text}");
    f.got_no_enter(PASTE_END);
}

/// Over the idle footer, or with options that agy's shape does not cover.
#[test]
fn a_dialog_that_does_not_look_like_one_gets_no_enter() {
    let page = AGY_EDIT.replace("Accept this file edit?", "Fetch this page?");
    let plain = page.replace("> 1. Yes", "> Yes").replace("  2. No", "  No");
    let no_cursor = page.replace("> 1. Yes", "  1. Yes");
    assert!(plain != page && no_cursor != page);
    for dialog in [
        page.replace("esc to cancel", "? for shortcuts"),
        plain.replace("esc to cancel", "? for shortcuts"),
        plain,
        no_cursor,
    ] {
        let Some(f) = fixture(Antigravity) else {
            return;
        };
        f.put("after", &screen(&dialog, (1, 1)));
        f.start();
        let (ok, text) = Fixture::output(&mut f.assign());
        assert!(
            !ok && text.contains("Enter not pressed"),
            "{dialog}: {text}"
        );
        f.got_no_enter(PASTE_END);
    }
}

/// The paste does not touch Claude Code's session file, so a status it does not know is news.
#[test]
fn a_session_file_that_turns_unknown_during_the_paste_gets_no_enter() {
    let Some(f) = fixture(Claude) else { return };
    f.put(
        "on_paste",
        "for s in claude/sessions/*.json; do sed 's/\"idle\"/\"asking\"/' \"$s\" > s && mv s \"$s\"; done",
    );
    f.start();
    let (ok, text) = Fixture::output(&mut f.assign());
    assert!(!ok && text.contains("\"asking\""), "{text}");
    f.got_no_enter(PASTE_END);
}

#[test]
fn clear_types_its_line_and_presses_enter_unless_a_dialog_opens() {
    for kind in [Claude, Antigravity, Generic] {
        let Some(f) = fixture(kind) else { return };
        // The menu of commands covers the bottom of the screen.
        f.put(
            "after",
            &screen("> /clear\n  /clear  start again\n  /help", (1, 9)),
        );
        f.start();
        let (ok, text) = f.run(&["clear", "X1"]);
        assert!(ok, "{kind:?}: {text}");
        f.wait_for("Enter", || f.received() == "/clear\r");

        let Some(f) = fixture(kind) else { return };
        f.put("after", "");
        let dialog = match kind {
            Antigravity => AGY_EDIT.replace("Accept this file edit?", "Fetch this page?"),
            _ => "Do you want to proceed?\n> 1. Yes".into(),
        };
        f.put("dialog", &screen(&dialog, (1, 1)));
        f.start();
        let (ok, text) = f.on_a_slow_tmux(f.home.pitwall(&["clear", "X1"]));
        assert!(
            !ok && text.contains("Enter was not pressed") && text.contains("question"),
            "{kind:?}: {text}"
        );
        f.got_no_enter("/clear");
    }
}

/// tmux would take the letters as commands of its own there.
#[test]
fn clear_types_nothing_in_copy_mode() {
    let Some(f) = fixture(Claude) else { return };
    f.start();
    f.tmux.run(&["copy-mode", "-t", "=X1:"]).unwrap();
    let (ok, text) = f.run(&["clear", "X1"]);
    assert!(!ok && text.contains("copy mode"), "{text}");
    assert_eq!(f.received(), "");
}

/// opencode's database is read before its screen: a question that opens during a slow read shows.
#[test]
fn a_question_that_opens_while_the_database_is_read_is_waiting() {
    let Some(f) = fixture(Opencode) else { return };
    f.put(
        "dialog",
        &screen("  ┃  △ Permission required\n  ┃  Allow once", (1, 1)),
    );
    f.start();
    let root = f.home.path().display();
    f.program(
        "sqlite3",
        &format!(
            "#!/bin/sh\n: > '{root}/go'\nwhile [ ! -e '{root}/drawn' ]; do sleep 0.05; done\n\
             sleep 0.2\nPATH=${{PATH#*:}} exec sqlite3 \"$@\"\n"
        ),
    );
    let path = std::env::var("PATH").unwrap();
    let mut status = f.home.pitwall(&["status", "--json", "X1"]);
    let (_, text) =
        Fixture::output(status.env("PATH", format!("{}:{path}", f.file("bin").display())));
    assert!(f.file("drawn").exists(), "the slow read never ran");
    assert!(text.contains("\"waiting\""), "{text}");
}
