//! The codex kind through the built binary, on a private tmux server, against a shell stand-in
//! that sets the terminal title as Codex does. Nothing here can reach a real Codex or `~/.codex`.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime};

use common::Home;
use pitwall::state::{AgentState, State};
use pitwall::tui::app::App;
use pitwall::tui::render;
use pitwall::tui::theme::Theme;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use serde_json::{Value, json};

/// The first 29 characters of a made-up thread id, as the title shows them.
const SHOWN: &str = "01a00000-1111-7222-8333-44444";
const ID: &str = "01a00000-1111-7222-8333-444444444444";
/// The day its first digits say it was made.
const DAY: &str = "codex/sessions/2026/08/14";
const MODEL: &str = "gpt-6.1-sol";
const HIDE_CURSOR: &str = "\x1b[?25l";
const BRACKETED_PASTE: &str = "\x1b[?2004h";
const PLACEHOLDER: &str = "Ask Codex to do anything";
/// Printed first, in one write with the rest, so a test knows the screen was read.
const DRAWN: &str = "drawn";

struct Fixture {
    home: Home,
}

/// `None`, said out loud, when tmux is missing.
fn fixture() -> Option<Fixture> {
    if Command::new("tmux").arg("-V").output().is_err() {
        eprintln!("skipped: tmux is not installed");
        return None;
    }
    let f = Fixture { home: Home::new() };
    fs::create_dir(f.work()).unwrap();
    fs::create_dir(f.home.path().join("codex")).unwrap();
    f.put("codex.sh", STAND_IN);
    f.put("reads.pl", READS);
    f.configure("--no-daemon -c tui.terminal_title=x");
    Some(f)
}

/// Prints the file `screen` and stays. `sleep` rather than `cat`, which the pane runs before the
/// command replaces it. Other files beside it change what it does:
/// - `exits`: ends at once.
/// - `titles`: writes that title without end.
/// - `reads`: takes six keys as Codex's input box does, showing them there, prints that file, and
///   keeps the next key in `entered`. Before that key it runs `runs`, if there is one.
const STAND_IN: &str = r#"
cd "$(dirname "$0")"
printf '%s' "$CODEX_HOME" > codex_home
[ -e titles ] && t=$(cat titles) && while :; do printf '%s' "$t"; done
[ -e reads ] && stty raw -echo
cat screen
[ -e exits ] && exit 0
[ -e reads ] && exec perl reads.pl
exec sleep 600
"#;

/// Not in the shell, which `clear` would refuse to type into.
const READS: &str = r#"
$| = 1;
my $typed = '';
sysread(STDIN, $typed, 1, length $typed) while length $typed < 6;
print "\r\033[K› $typed";
system 'cat', 'reads';
system 'sh', 'runs' if -e 'runs';
open my $entered, '>', 'entered';
sysread(STDIN, my $key, 1);
syswrite($entered, $key);
exec 'sleep', '600';
"#;

fn title(run: &str) -> String {
    format!("\x1b]2;{run} | {SHOWN}... | {MODEL}\x07")
}

/// The bottom of Codex's screen as 0.179.0 draws it in the test's 80 by 24 pane, with the cursor
/// in its input box: `status` two rows above it, and `input` in it.
fn screen(status: &str, input: &str, column: usize) -> String {
    let rule = "─".repeat(80);
    format!(
        "\x1b[17;1H{status}\x1b[19;1H{rule}\x1b[20;1H› {input}\x1b[21;1H{rule}\
         \x1b[22;1H  {MODEL} high · ~/work/acme\x1b[23;1H  ← for agents · ? for shortcuts\
         \x1b[20;{column}H"
    )
}

/// The empty prompt under the title `run`.
fn prompt(run: &str) -> String {
    title(run) + &screen("", &format!("\x1b[2m{PLACEHOLDER}\x1b[0m"), 3)
}

/// The end of a turn: Codex writes its answer, and only the footer still says so.
fn answering(run: &str) -> String {
    let footer = "\x1b[23;1H\x1b[K  ← for agents · esc to interrupt\x1b[20;3H";
    title(run) + &screen("• In the quiet hum of a lab, a robot", PLACEHOLDER, 3) + footer
}

/// A dialog with a text field, under the title `Ready`.
fn field(head: &str, text: &str) -> String {
    title("Ready")
        + &format!(
            "\x1b[20;1H  {head}\x1b[22;1H› {text}\x1b[24;1H  enter submit · esc back\x1b[22;3H"
        )
}

impl Fixture {
    fn work(&self) -> PathBuf {
        self.home.path().join("work")
    }

    fn configure(&self, args: &str) {
        let root = self.home.path().display();
        let keys = format!("home = \"{root}/codex\"\nmodel = \"{MODEL}\"\n");
        self.configure_with(&format!("-m {{model}} {args}"), &keys);
    }

    fn configure_with(&self, args: &str, keys: &str) {
        let root = self.home.path().display();
        self.home.write_config(&format!(
            "[kind.codex]\nprefix = \"C\"\ndir = \"{root}/work\"\n\
             command = \"sh {root}/codex.sh {args}\"\n{keys}"
        ));
    }

    /// Writes one of the files the stand-in looks for.
    fn put(&self, file: &str, text: &str) {
        fs::write(self.home.path().join(file), text).unwrap();
    }

    fn remove(&self, file: &str) {
        fs::remove_file(self.home.path().join(file)).unwrap();
    }

    /// Runs the binary and returns whether it worked and what it printed, errors included.
    fn run(&self, args: &[&str]) -> (bool, String) {
        let out = self.home.pitwall(args).output().unwrap();
        let text = [out.stdout, out.stderr].concat();
        (out.status.success(), String::from_utf8(text).unwrap())
    }

    /// What the next agent to start prints.
    fn next_prints(&self, output: &str) {
        self.put("screen", &format!("\x1b[2J\x1b[H{DRAWN}\n{output}"));
    }

    /// Starts `name` on a pane that prints `output`.
    fn start(&self, name: &str, output: &str) {
        self.next_prints(output);
        let (ok, text) = self.run(&["start", name]);
        assert!(ok, "{text}");
        common::wait_for_command(&self.home.tmux(), name, "sleep");
        self.wait_for(name, DRAWN);
    }

    /// Starts `name` on an empty prompt that takes keys, and prints `after` once it has six.
    fn start_reading(&self, name: &str, after: &str) {
        self.put("reads", after);
        self.next_prints(&prompt("Ready"));
        let (ok, text) = self.run(&["start", name]);
        assert!(ok, "{text}");
        common::wait_for_command(&self.home.tmux(), name, "perl");
    }

    fn wait_for(&self, name: &str, text: &str) {
        let tmux = self.home.tmux();
        for _ in 0..100 {
            if tmux.capture(name, 60).unwrap().contains(text) {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("{name} never showed {text:?}");
    }

    /// Writes the rollout of thread `id`, which ran in `cwd`, with one finished turn.
    fn rollout(&self, id: &str, cwd: &Path) {
        let day = self.home.path().join(DAY);
        fs::create_dir_all(&day).unwrap();
        let text: String = [
            json!({"type": "session_meta", "payload": {"id": id, "cwd": cwd}}),
            json!({"type": "event_msg", "payload": {"type": "task_started"}}),
            json!({"type": "turn_context", "payload": {"model": "gpt-6.1-sol-mini"}}),
            json!({"type": "token_usage_record", "payload": {
                "model": "gpt-6.1-sol-mini", "thread_token_usage": {"total_tokens": 4321}}}),
            json!({"type": "event_msg", "payload": {"type": "task_complete",
                "last_agent_message": "The poll is fixed.\nterminado #12 \u{1b}]0;pwned\u{7}"}}),
        ]
        .iter()
        .map(|line| format!("{line}\n"))
        .collect();
        fs::write(
            day.join(format!("rollout-2026-08-14T03-04-05-{id}.jsonl")),
            text,
        )
        .unwrap();
    }

    fn row(&self, name: &str) -> Value {
        let out = self
            .home
            .pitwall(&["status", "--json", name])
            .output()
            .unwrap();
        let v: Value = serde_json::from_slice(&out.stdout).unwrap();
        let rows = v.as_array().or_else(|| v["agents"].as_array()).unwrap();
        rows[0].clone()
    }
}

#[test]
fn the_title_gives_the_state() {
    let Some(f) = fixture() else { return };
    let cases = [
        (prompt("Ready"), "idle", Value::Null),
        (prompt("⠴ Working"), "working", Value::Null),
        (prompt("⠴ Starting"), "unknown", Value::Null),
        (answering("⠴ Thinking"), "working", Value::Null),
        (answering("Ready"), "unknown", Value::Null),
        (
            title("[ . ] Action Required"),
            "waiting",
            "asks for an approval".into(),
        ),
        (
            title("[ ! ] Action Required") + "Would you like to run the following command?",
            "waiting",
            "asks: Would you like to run the following command?".into(),
        ),
        (
            "Trust this folder? Codex can read, edit, and run files here.".into(),
            "waiting",
            "asks whether to trust this folder".into(),
        ),
    ];
    for (i, (output, state, note)) in cases.into_iter().enumerate() {
        let name = format!("C{}", i + 1);
        f.start(&name, &output);
        let row = f.row(&name);
        assert_eq!(row["state"], state, "{output:?}: {row}");
        assert_eq!(row["note"], note, "{output:?}");
        assert_eq!(row["model"], MODEL);
    }
}

#[test]
fn a_hostile_title_is_unknown_and_never_shown() {
    let Some(f) = fixture() else { return };
    let titles = [
        format!("Ready | {MODEL}"),
        format!("pwned Ready | {SHOWN}... | {MODEL}"),
        format!("Ready | ../../../../../../../pwned/x... | {MODEL}"),
        format!("Ready | {SHOWN}... | {MODEL} | pwned"),
        format!("Ready | {SHOWN}... | pwned\u{9b}2J"),
        format!("Ready | {SHOWN}... | #(touch pwned)"),
    ];
    for (i, title) in titles.iter().enumerate() {
        let name = format!("C{}", i + 1);
        f.start(&name, &(prompt("Ready") + &format!("\x1b]2;{title}\x07")));
        let row = f.row(&name);
        assert_eq!(row["state"], "unknown", "{title:?}: {row}");
        assert!(!row.to_string().contains("pwned"), "{title:?}: {row}");
        let (ok, text) = f.run(&["clear", &name]);
        assert!(!ok && !text.contains("pwned"), "{title:?}: {text}");
    }
    assert_eq!(fs::read_dir(f.work()).unwrap().count(), 0);
}

#[test]
fn a_command_that_does_not_set_the_title_is_named() {
    let Some(f) = fixture() else { return };
    f.configure("--no-daemon");
    f.start("C1", &screen("", PLACEHOLDER, 3));
    let row = f.row("C1");
    assert_eq!(row["state"], "unknown");
    let why = row["reason"].as_str().unwrap();
    assert!(
        why.contains("tui.terminal_title=") && why.contains("kind.codex.command"),
        "{why}"
    );
}

#[test]
fn clear_and_assign_type_only_at_the_prompt() {
    let Some(f) = fixture() else { return };
    let brief = f.home.path().join("brief.md");
    fs::write(&brief, "Fix the poll\nin src/poll.rs\n").unwrap();
    let brief = brief.to_str().unwrap();
    let empty = "empty prompt";
    let vi = format!("\x1b[2J\x1b[H{}{DRAWN}\x1b[1;1H", "\n~".repeat(22));
    let presets = "\x1b[17;39H─ Presets ──────────────────────────────\
                   \x1b[19;39H  No presets saved. Press n to create…  ──\
                   \x1b[21;39H  n · new   s · from settings           ──\
                   \x1b[22;39H  e · edit   d · delete   esc · close    \x1b[20;3H";
    let busy = [
        // `/permissions` is open: the title still says Ready, and Enter would pick an option.
        (
            title("Ready") + HIDE_CURSOR + "› 1. Ask for approval (current)\n  2. Full Access",
            empty,
        ),
        // `/review`, `/rename`: Enter would submit whatever was typed.
        (
            field(
                "Custom review instructions",
                "Type instructions and press Enter",
            ),
            empty,
        ),
        (field("Name thread", "Type a name and press Enter"), empty),
        // `/mention` puts an `@` in the box and a list above it.
        (
            title("Ready") + &screen("  enter/tab insert · esc close", "@", 4),
            empty,
        ),
        // `/presets` leaves the placeholder and the last row in sight.
        (prompt("Ready") + presets, empty),
        // Ctrl-R searches from the last row.
        (
            prompt("Ready") + "\x1b[23;1H\x1b[K  reverse-i-search: ",
            empty,
        ),
        // Ctrl-G opens the draft in an editor, which tmux still calls `codex`.
        (title("Ready") + &vi, empty),
        (title("Ready") + &screen("", "hello there", 14), empty),
        // A command of the turn wrote the title.
        (
            title("Ready") + &screen("• Working (3s • esc to interrupt)", PLACEHOLDER, 3),
            "shows a turn",
        ),
        (answering("Ready"), "shows a turn"),
        (prompt("⠴ Working"), "mid turn"),
        (title("[ . ] Action Required"), "approval"),
        ("Trust this folder?".into(), "approval"),
    ];
    for (i, (output, why)) in busy.iter().enumerate() {
        let name = format!("C{}", i + 1);
        f.start(&name, &format!("{BRACKETED_PASTE}{output}"));
        for args in [&["clear", &name][..], &["assign", &name, brief]] {
            let (ok, text) = f.run(args);
            assert!(!ok && text.contains(why), "{args:?} on {output:?}: {text}");
        }
        let screen = f.home.tmux().capture(&name, 60).unwrap();
        assert!(
            !screen.contains("/clear") && !screen.contains("poll"),
            "{screen}"
        );
    }
    f.start("C99", &format!("{BRACKETED_PASTE}{}", prompt("Ready")));
    let (ok, text) = f.run(&["assign", "C99", brief]);
    assert!(ok, "{text}");
    f.wait_for("C99", "in src/poll.rs");
}

/// Only the title tells of this approval: no mark is on screen.
#[test]
fn an_approval_that_opens_during_the_paste_gets_no_enter() {
    let Some(f) = fixture() else { return };
    let brief = f.home.path().join("brief.md");
    fs::write(&brief, "Fix the poll\n").unwrap();
    f.put("reads", &title("[ ! ] Action Required"));
    f.next_prints(&format!("{BRACKETED_PASTE}{}", prompt("Ready")));
    let (ok, text) = f.run(&["start", "C1"]);
    assert!(ok, "{text}");
    common::wait_for_command(&f.home.tmux(), "C1", "perl");
    let (ok, text) = f.run(&["assign", "C1", brief.to_str().unwrap()]);
    assert!(
        !ok && text.contains("after the paste, Enter not pressed") && text.contains("approval"),
        "{text}"
    );
}

#[test]
fn clear_presses_enter_only_on_its_own_text() {
    let Some(f) = fixture() else { return };
    f.start_reading("C1", "");
    let (ok, text) = f.run(&["clear", "C1"]);
    assert!(ok, "{text}");
    common::wait_for_command(&f.home.tmux(), "C1", "sleep");
    let entered = || fs::read_to_string(f.home.path().join("entered")).unwrap();
    assert_eq!(entered(), "\r");

    // What may come up between the first look and Enter.
    let field = field("Name thread", "/clear");
    let turn = "\x1b7\x1b[17;1H• Working (0s • esc to interrupt)\x1b8";
    let copy_mode = "tmux copy-mode -t \"$TMUX_PANE\"";
    for (i, (after, runs)) in [
        (title("⠴ Working").as_str(), ""),
        (HIDE_CURSOR, ""),
        (" it", ""),
        (&field, ""),
        (turn, ""),
        ("", copy_mode),
    ]
    .into_iter()
    .enumerate()
    {
        f.put("runs", runs);
        let name = format!("C{}", i + 2);
        f.put("entered", "");
        f.start_reading(&name, after);
        let (ok, text) = f.run(&["clear", &name]);
        assert!(
            !ok && text.contains("Enter was not pressed"),
            "{after:?} {runs:?}: {text}"
        );
        assert_eq!(entered(), "", "{after:?} {runs:?}");
    }
}

#[test]
fn clear_refuses_a_pane_in_copy_mode() {
    let Some(f) = fixture() else { return };
    f.start("C1", &prompt("Ready"));
    f.home.tmux().run(&["copy-mode", "-t", "=C1:"]).unwrap();
    let (ok, text) = f.run(&["clear", "C1"]);
    assert!(!ok && text.contains("copy mode"), "{text}");
    f.home
        .tmux()
        .run(&["send-keys", "-t", "=C1:", "-X", "cancel"])
        .unwrap();
    assert_eq!(f.row("C1")["state"], "idle", "nothing was typed");
}

#[test]
fn a_dead_pane_is_stopped_whatever_its_title_says() {
    let Some(f) = fixture() else { return };
    f.put("exits", "");
    f.next_prints(&prompt("Ready"));
    let (ok, text) = f.run(&["start", "C1"]);
    assert!(ok, "{text}");
    let tmux = f.home.tmux();
    let died = (0..100).any(|_| {
        std::thread::sleep(Duration::from_millis(50));
        tmux.list_panes().unwrap().iter().any(|p| p.dead)
    });
    assert!(died);
    let shown = tmux.pane_format("C1", "#{pane_title}").unwrap();
    assert!(shown.starts_with("Ready | "), "{shown}");
    let row = f.row("C1");
    assert_eq!(row["state"], "stopped", "{row}");
    assert!(row["note"].as_str().unwrap().contains("exited"), "{row}");
}

#[test]
fn codex_gets_the_home_pitwall_reads_whatever_the_server_holds() {
    let Some(f) = fixture() else { return };
    let given = || fs::read_to_string(f.home.path().join("codex_home")).unwrap();
    f.start("C1", &prompt("Ready"));
    assert_eq!(given(), f.home.path().join("codex").to_str().unwrap());
    f.home
        .tmux()
        .run(&["set-environment", "-g", "CODEX_HOME", "/elsewhere"])
        .unwrap();
    // The default home is passed too.
    let default = f.home.path().join("home/.codex");
    f.configure_with("--no-daemon", "");
    f.next_prints(&prompt("Ready"));
    let (ok, text) = f.run(&["start", "C2"]);
    assert!(!ok && text.contains("is not a folder"), "{text}");
    fs::create_dir(&default).unwrap();
    f.start("C2", &prompt("Ready"));
    assert_eq!(given(), default.to_str().unwrap());
}

#[test]
fn a_command_that_may_leave_a_server_behind_is_noted() {
    let Some(f) = fixture() else { return };
    f.configure("-c tui.terminal_title=x");
    f.start("C1", &prompt("Ready"));
    let row = f.row("C1");
    assert_eq!(row["state"], "idle", "{row}");
    assert!(
        row["note"].as_str().unwrap().contains("--no-daemon"),
        "{row}"
    );
}

#[test]
fn a_flag_without_its_placeholder_is_an_error() {
    let Some(f) = fixture() else { return };
    let home = format!("home = \"{}/codex\"\n", f.home.path().display());
    f.configure_with("--no-daemon", &home);
    for flag in ["--model", "--effort"] {
        let (ok, text) = f.run(&["start", "C1", flag, "high"]);
        assert!(!ok && text.contains(&format!("{flag} needs")), "{text}");
    }
}

#[test]
fn a_session_started_by_hand_reads_the_rollout_of_its_own_folder() {
    let Some(f) = fixture() else { return };
    let elsewhere = f.home.path().join("elsewhere");
    fs::create_dir(&elsewhere).unwrap();
    f.rollout(ID, &elsewhere);
    f.next_prints(&prompt("Ready"));
    // `exec` in place of the shell keeps the pane's folder: the stand-in changes its own.
    let command = format!(
        "cat '{}'; exec sleep 600",
        f.home.path().join("screen").display()
    );
    let tmux = f.home.tmux();
    tmux.new_session("C1", &elsewhere, &[], &command).unwrap();
    common::wait_for_command(&tmux, "C1", "sleep");
    f.wait_for("C1", DRAWN);
    let row = f.row("C1");
    assert!(row["last"].is_string(), "{row}");
}

#[test]
fn restart_keeps_the_model_and_effort_and_drops_the_old_title() {
    let Some(f) = fixture() else { return };
    f.configure("-e {effort} --no-daemon -c tui.terminal_title=x");
    f.next_prints(&prompt("Ready"));
    let (ok, text) = f.run(&["start", "C1", "--model", "qwen3:1.7b", "--effort", "low"]);
    assert!(ok, "{text}");
    common::wait_for_command(&f.home.tmux(), "C1", "sleep");
    f.wait_for("C1", DRAWN);
    assert_eq!(f.row("C1")["state"], "idle");
    // The new Codex has not set its title yet.
    f.next_prints("starting");
    let (ok, text) = f.run(&["restart", "C1"]);
    assert!(ok, "{text}");
    f.wait_for("C1", "starting");
    let row = f.row("C1");
    assert_eq!(row["state"], "unknown", "{row}");
    assert_eq!(row["model"], "qwen3:1.7b");
    let format = |f: &Fixture, format: &str| f.home.tmux().pane_format("C1", format).unwrap();
    let command = format(&f, "#{pane_start_command}");
    assert!(command.contains("-m qwen3:1.7b -e low"), "{command}");
}

#[test]
fn restart_ends_the_old_process_before_it_drops_the_title() {
    let Some(f) = fixture() else { return };
    f.put("titles", &title("Ready"));
    let (ok, text) = f.run(&["start", "C1"]);
    assert!(ok, "{text}");
    let shown = || f.home.tmux().pane_format("C1", "#{pane_title}").unwrap();
    assert!((0..100).any(|_| {
        std::thread::sleep(Duration::from_millis(50));
        shown().starts_with("Ready")
    }));
    f.remove("titles");
    f.next_prints("starting");
    let (ok, text) = f.run(&["restart", "C1"]);
    assert!(ok, "{text}");
    f.wait_for("C1", "starting");
    assert_eq!(shown(), "");
}

/// In a split window the user's pane is the active one.
#[test]
fn restart_drops_the_title_of_the_agents_pane_and_not_of_the_active_one() {
    let Some(f) = fixture() else { return };
    f.start("C1", &prompt("Ready"));
    let tmux = f.home.tmux();
    let agent = tmux.pane_format("C1", "#{pane_id}").unwrap();
    tmux.run(&["split-window", "-t", "=C1:", "exec sleep 600"])
        .unwrap();
    tmux.run(&["select-pane", "-t", "=C1:", "-T", "notes"])
        .unwrap();
    let active = tmux.pane_format("C1", "#{pane_id}").unwrap();
    assert_ne!(active, agent);
    let title = |pane: &str| {
        let out = tmux.run(&["display-message", "-p", "-t", pane, "#{pane_title}"]);
        out.unwrap().trim_end().to_owned()
    };
    assert!(title(&agent).starts_with("Ready"), "{}", title(&agent));

    // The new Codex sets no title.
    f.next_prints("starting");
    let (ok, text) = f.run(&["restart", "C1"]);
    assert!(ok, "{text}");
    assert_eq!(title(&agent), "");
    assert_eq!(title(&active), "notes");
    assert_eq!(tmux.pane_format("C1", "#{pane_id}").unwrap(), active);
}

#[test]
fn the_rollout_gives_the_last_message_and_a_terminado_event() {
    let Some(f) = fixture() else { return };
    f.rollout(ID, &f.work());
    f.start("C1", &prompt("⠴ Working"));
    let mut watch = f
        .home
        .pitwall(&["watch"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    // Time for its first poll, which must see the turn run.
    std::thread::sleep(Duration::from_millis(1500));
    let ready = format!("Ready | {SHOWN}... | {MODEL}");
    f.home
        .tmux()
        .run(&["select-pane", "-t", "=C1:", "-T", &ready])
        .unwrap();
    let ended = (0..200).any(|_| {
        std::thread::sleep(Duration::from_millis(50));
        watch.try_wait().unwrap().is_some()
    });
    if !ended {
        watch.kill().unwrap();
    }
    let out = watch.wait_with_output().unwrap();
    assert_eq!(
        String::from_utf8(out.stdout).unwrap(),
        "C1: terminado #12 \u{fffd}]0;pwned\u{fffd}\n"
    );
    let row = f.row("C1");
    assert_eq!(row["state"], "idle", "{row}");
    assert_eq!(row["session_id"], ID);
    assert_eq!(row["model"], "gpt-6.1-sol-mini", "the one in use");
    assert_eq!(row["tokens"], 4321);
    assert!(row["cost"].is_null() && row["note"].is_null(), "{row}");
}

#[test]
fn the_state_stands_when_the_rollout_cannot_be_used() {
    let Some(f) = fixture() else { return };
    f.start("C1", &prompt("Ready"));
    // The state and no message, whatever the note says.
    let note = || {
        let row = f.row("C1");
        assert_eq!(row["state"], "idle", "{row}");
        assert_eq!(row["last"], Value::Null, "{row}");
        row["note"].as_str().unwrap_or_default().to_owned()
    };
    assert_eq!(note(), "", "there is none before the first turn");

    f.rollout(ID, Path::new("/other"));
    assert!(note().contains("another folder"));

    f.rollout(ID, &f.work());
    assert!(f.row("C1")["last"].is_string());
    f.rollout(&format!("{SHOWN}5555555"), &f.work());
    assert!(note().contains("more than one"));
}

#[test]
fn the_detail_pane_shows_the_tokens() {
    let mut row = AgentState::stopped("C1", "codex");
    row.state = State::Idle;
    row.tokens = Some(4321);
    let now = SystemTime::UNIX_EPOCH;
    let mut app = App::new(Vec::new(), now);
    app.set_rows(vec![row], now);
    let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
    let theme = Theme::truecolor();
    terminal
        .draw(|frame| render::draw(frame, &mut app, &theme))
        .unwrap();
    let screen = terminal.backend().to_string();
    assert!(screen.contains("idle · 4321 tokens"), "{screen}");
}
