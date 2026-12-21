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
const MODEL: &str = "gpt-6.1-sol";
const HIDE_CURSOR: &str = "\x1b[?25l";
const BRACKETED_PASTE: &str = "\x1b[?2004h";
/// Printed last, so a test knows the rest was read.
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
    // `sleep` rather than `cat`, which the pane runs before the command replaces it.
    let script = format!(
        "cat '{}'; exec sleep 600\n",
        f.home.path().join("screen").display()
    );
    fs::write(f.home.path().join("codex.sh"), script).unwrap();
    f.configure("-c tui.terminal_title=x");
    Some(f)
}

fn title(run: &str) -> String {
    format!("\x1b]2;{run} | {SHOWN}... | {MODEL}\x07")
}

impl Fixture {
    fn work(&self) -> PathBuf {
        self.home.path().join("work")
    }

    fn configure(&self, args: &str) {
        let root = self.home.path().display();
        self.home.write_config(&format!(
            "[kind.codex]\nprefix = \"C\"\ndir = \"{root}/work\"\nhome = \"{root}/codex\"\n\
             command = \"sh {root}/codex.sh -m {{model}} {args}\"\nmodel = \"{MODEL}\"\n"
        ));
    }

    /// Runs the binary and returns whether it worked and what it printed, errors included.
    fn run(&self, args: &[&str]) -> (bool, String) {
        let out = self.home.pitwall(args).output().unwrap();
        let text = [out.stdout, out.stderr].concat();
        (out.status.success(), String::from_utf8(text).unwrap())
    }

    /// What the next agent to start prints.
    fn next_prints(&self, output: &str) {
        fs::write(
            self.home.path().join("screen"),
            format!("{output}\n{DRAWN}\n"),
        )
        .unwrap();
    }

    /// Starts `name` on a pane that prints `output`.
    fn start(&self, name: &str, output: &str) {
        self.next_prints(output);
        let (ok, text) = self.run(&["start", name]);
        assert!(ok, "{text}");
        self.wait_for(name, DRAWN);
    }

    fn wait_for(&self, name: &str, text: &str) {
        let tmux = self.home.tmux();
        common::wait_for_command(&tmux, name, "sleep");
        for _ in 0..60 {
            if tmux.capture(name, 60).unwrap().contains(text) {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("{name} never showed {text:?}");
    }

    /// Writes the rollout of thread `id`, which ran in `cwd`, with one finished turn.
    fn rollout(&self, id: &str, cwd: &Path) {
        let day = self.home.path().join("codex/sessions/2026/01/02");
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
            day.join(format!("rollout-2026-01-02T03-04-05-{id}.jsonl")),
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
        (title("Ready"), "idle", Value::Null),
        (title("⠴ Working"), "working", Value::Null),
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
        f.start(&name, &format!("\x1b]2;{title}\x07"));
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
    f.configure("");
    f.start("C1", "> Ask Codex to do anything");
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
    let busy = [
        // `/permissions` is open: the title still says Ready, and Enter would pick an option.
        (title("Ready") + HIDE_CURSOR, "menu"),
        (title("⠴ Working"), "mid turn"),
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
    f.start("C9", &format!("{BRACKETED_PASTE}{}", title("Ready")));
    let (ok, text) = f.run(&["clear", "C9"]);
    assert!(ok, "{text}");
    f.wait_for("C9", "/clear");
    let (ok, text) = f.run(&["assign", "C9", brief]);
    assert!(ok, "{text}");
    f.wait_for("C9", "in src/poll.rs");
}

#[test]
fn restart_keeps_the_model_and_drops_the_old_title() {
    let Some(f) = fixture() else { return };
    f.next_prints(&title("Ready"));
    let (ok, text) = f.run(&["start", "C1", "--model", "qwen3:1.7b"]);
    assert!(ok, "{text}");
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
    assert!(command.contains("-m qwen3:1.7b"), "{command}");
}

#[test]
fn the_rollout_gives_the_last_message_and_a_terminado_event() {
    let Some(f) = fixture() else { return };
    f.rollout(ID, &f.work());
    f.start("C1", &title("⠴ Working"));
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
    f.start("C1", &title("Ready"));
    let row = f.row("C1");
    assert_eq!(
        (&row["state"], &row["last"]),
        (&"idle".into(), &Value::Null)
    );
    assert_eq!(
        row["note"],
        Value::Null,
        "there is none before the first turn"
    );

    f.rollout(ID, Path::new("/other"));
    let row = f.row("C1");
    assert_eq!(
        (&row["state"], &row["last"]),
        (&"idle".into(), &Value::Null)
    );
    assert!(row["note"].as_str().unwrap().contains("another folder"));

    f.rollout(ID, &f.work());
    assert!(f.row("C1")["last"].is_string());
    f.rollout(&format!("{SHOWN}5555555"), &f.work());
    let row = f.row("C1");
    assert_eq!(
        (&row["state"], &row["last"]),
        (&"idle".into(), &Value::Null)
    );
    assert!(row["note"].as_str().unwrap().contains("more than one"));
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
