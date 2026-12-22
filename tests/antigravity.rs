//! The antigravity kind against a private tmux server, a fake `agy` that prints a screen, and a
//! data folder built from the SQL fixtures. Nothing here can reach the real agents or
//! `~/.gemini`.

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;

use pitwall::config::Config;
use pitwall::kinds::{self, Ctx, StartArgs};
use pitwall::labels::Labels;
use pitwall::state::{AgentState, Source, State};
use pitwall::tmux::Tmux;

const KIND: &str = "antigravity";

struct Fixture {
    ctx: Ctx,
    /// The program the stand-in ends in, by its `exec`.
    program: String,
    work: tempfile::TempDir,
    data: tempfile::TempDir,
    _root: tempfile::TempDir,
}

impl Drop for Fixture {
    #[expect(
        clippy::let_underscore_must_use,
        reason = "best-effort cleanup: the server may already be gone"
    )]
    fn drop(&mut self) {
        let _ = self.ctx.tmux.run(&["kill-server"]);
    }
}

/// `command` stands in for `agy --model {model}`: it prints a screen, then `exec`s a program.
fn fixture(command: &str) -> Option<Fixture> {
    for tool in ["tmux", "sqlite3"] {
        if Command::new(tool).arg("-V").output().is_err() {
            eprintln!("skipped: {tool} is not installed");
            return None;
        }
    }
    let root = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let text = format!(
        "[tmux]\nsocket = \"{}\"\n\n[kind.antigravity]\nprefix = \"G\"\ndir = \"{}\"\n\
         command = \"{}\"\ndata_dir = \"{}\"\n",
        root.path().join("sock").display(),
        work.path().display(),
        command.replace('\\', "\\\\").replace('"', "\\\""),
        data.path().display(),
    );
    let config = Config::from_toml(&text, root.path()).unwrap();
    let tmux = Tmux::new(config.tmux.socket_override().unwrap_or_default()).unwrap();
    let program = command
        .rsplit_once("exec ")
        .and_then(|(_, rest)| rest.split([' ', '\'']).next())
        .expect("a stand-in ends in exec")
        .to_string();
    Some(Fixture {
        ctx: Ctx::new(config, tmux, Labels::default()),
        program,
        work,
        data,
        _root: root,
    })
}

impl Fixture {
    fn start(&self, name: &str, model: Option<&str>) {
        (kinds::by_name(KIND).unwrap().start)(
            &self.ctx,
            name,
            &StartArgs {
                model: model.map(str::to_string),
                ..StartArgs::default()
            },
        )
        .unwrap();
        // Read only once the stand-in is its program in its folder and its screen shows.
        common::wait_for_command(&self.ctx.tmux, name, &self.program);
        assert!(
            (0..40).any(|_| {
                std::thread::sleep(std::time::Duration::from_millis(50));
                !self.ctx.tmux.capture(name, 20).unwrap().trim().is_empty()
            }),
            "{name}'s stand-in printed nothing"
        );
    }

    fn read(&self, name: &str) -> AgentState {
        let panes = self.ctx.tmux.list_panes().unwrap();
        kinds::read_all(&self.ctx, &panes, &[name.to_string()]).remove(0)
    }

    fn option(&self, name: &str, option: &str) -> Option<String> {
        self.ctx.tmux.session_option(name, option).unwrap()
    }

    fn screen_shows(&self, name: &str, text: &str) -> bool {
        (0..40).any(|_| {
            std::thread::sleep(std::time::Duration::from_millis(50));
            self.ctx.tmux.capture(name, 20).unwrap().contains(text)
        })
    }

    /// The fixture conversations, with the agent's folder as theirs.
    fn load_conversations(&self) {
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/antigravity");
        let load = |db: PathBuf, sql: String| {
            // On stdin: a script starting with `--` would read as an option.
            let mut child = Command::new("sqlite3")
                .arg(&db)
                .stdin(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            std::io::Write::write_all(&mut child.stdin.take().unwrap(), sql.as_bytes()).unwrap();
            let out = child.wait_with_output().unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        let dir = std::fs::canonicalize(self.work.path()).unwrap();
        let summaries = std::fs::read_to_string(fixtures.join("summaries.sql")).unwrap();
        load(
            self.data.path().join("conversation_summaries.db"),
            summaries.replace("@DIR@", &dir.to_string_lossy()),
        );
        std::fs::create_dir(self.data.path().join("conversations")).unwrap();
        load(
            self.data.path().join("conversations/c2.db"),
            std::fs::read_to_string(fixtures.join("conversation.sql")).unwrap(),
        );
    }
}

const BUSY: &str =
    "sh -c 'printf \"esc to cancel    auto · Gemini 4 Neon · high\\n\"; exec sleep 600' {model}";
const ASKING: &str = "sh -c 'printf \"Run this command?\\n> 1. Yes\\nesc to cancel   auto · Gemini 4 Neon · high\\n\"; exec cat' {model}";
/// agy's file edit dialog: the busy mark stays, and the footer has items after the effort.
const EDIT_DIALOG: &str = "sh -c 'printf \"Reason: outside workspace\\nAccept this file edit?\\n> 1. Yes, accept this change\\n  2. Yes, and always allow non-workspace access\\n  3. No, reject this change\\n  ↑/↓ Navigate · f full diff\\nesc to cancel   auto · Gemini Carbon · high · ⚑ 1 needs you · alt+[ agents\\n\"; exec cat' {model}";
/// agy at its prompt: the idle mark under its input box's rule, which `clear` needs as proof, and
/// no status line.
const IDLE: &str = "sh -c 'printf \"────\\n? for shortcuts\\n\"; exec cat' {model}";

#[test]
fn the_busy_mark_is_working_and_a_missing_conversation_is_a_note() {
    let Some(f) = fixture(BUSY) else { return };
    f.start("G1", None);
    assert!(f.screen_shows("G1", "esc to cancel"));
    let s = f.read("G1");
    assert_eq!(s.state, State::Working);
    assert_eq!(s.source, Source::Screen);
    assert_eq!(s.model.as_deref(), Some("gemini-4-neon-high"));
    let note = s.note.unwrap();
    assert!(note.contains("conversation_summaries.db"), "{note}");
    assert_eq!(
        f.option("G1", "@pitwall_model").as_deref(),
        Some("gemini-4-neon-high")
    );
    assert_eq!(
        f.option("G1", "@pitwall_dir").map(PathBuf::from).as_deref(),
        Some(f.work.path())
    );
}

#[test]
fn a_file_edit_dialog_is_waiting_and_names_the_model_alone() {
    let Some(f) = fixture(EDIT_DIALOG) else {
        return;
    };
    f.load_conversations();
    f.start("G7", None);
    assert!(f.screen_shows("G7", "alt+[ agents"));
    let s = f.read("G7");
    assert_eq!(s.state, State::Waiting);
    assert_eq!(s.model.as_deref(), Some("gemini-carbon-high"));
    assert_eq!(s.note.as_deref(), Some("asks: Accept this file edit?"));
}

#[test]
fn what_agy_asks_shows_even_with_no_conversation_to_read() {
    let Some(f) = fixture(EDIT_DIALOG) else {
        return;
    };
    f.start("G8", None);
    assert!(f.screen_shows("G8", "alt+[ agents"));
    let note = f.read("G8").note.unwrap();
    assert!(note.starts_with("asks: Accept this file edit?; "), "{note}");
    assert!(note.contains("no last message"), "{note}");
}

#[test]
fn reads_the_last_message_and_title_and_keeps_the_model_asked_for() {
    let Some(f) = fixture(IDLE) else { return };
    f.load_conversations();
    f.start("G2", Some("gemini-4-carbon-high"));
    let s = f.read("G2");
    assert_eq!(s.state, State::Idle);
    assert_eq!(s.note, None);
    assert_eq!(
        s.last.as_deref(),
        Some("Plan written to PLAN.md.\nTwo questions are open.")
    );
    assert_eq!(s.on.as_deref(), Some("A Newer Plan"));
    assert_eq!(s.session_id.as_deref(), Some("c2"));
    assert_eq!(
        s.model.as_deref(),
        Some("gemini-4-carbon-high"),
        "no status line on screen"
    );
}

#[test]
fn a_session_started_by_hand_reads_its_panes_folder() {
    let Some(f) = fixture(IDLE) else { return };
    f.load_conversations();
    f.ctx
        .tmux
        .new_session("G6", f.work.path(), &[], "cat")
        .unwrap();
    common::wait_for_command(&f.ctx.tmux, "G6", "cat");
    let s = f.read("G6");
    assert_eq!(s.session_id.as_deref(), Some("c2"), "{:?}", s.note);
    assert_eq!(s.model, None, "no status line and no model asked for");
}

#[test]
fn an_approval_waits_and_is_not_cleared() {
    let Some(f) = fixture(ASKING) else { return };
    f.start("G3", None);
    assert!(f.screen_shows("G3", "Run this command?"));
    assert_eq!(f.read("G3").state, State::Waiting);
    let clear = kinds::by_name(KIND).unwrap().clear.unwrap();
    let err = clear(&f.ctx, "G3").unwrap_err().to_string();
    assert!(err.contains("approval"), "{err}");
    assert!(!f.ctx.tmux.capture("G3", 20).unwrap().contains("/clear"));
}

#[test]
fn clear_types_into_an_idle_agent() {
    let Some(f) = fixture(IDLE) else { return };
    f.start("G4", None);
    (kinds::by_name(KIND).unwrap().clear.unwrap())(&f.ctx, "G4").unwrap();
    assert!(f.screen_shows("G4", "/clear"));
}

#[test]
fn restart_keeps_the_folder_and_model() {
    let Some(f) = fixture(IDLE) else { return };
    f.start("G5", Some("claude-opus-5-5-high"));
    let pid = |f: &Fixture| {
        f.ctx
            .tmux
            .list_panes()
            .unwrap()
            .into_iter()
            .find(|p| p.session == "G5")
            .unwrap()
            .pid
    };
    let before = pid(&f);
    (kinds::by_name(KIND).unwrap().restart.unwrap())(&f.ctx, "G5").unwrap();
    assert_ne!(pid(&f), before, "a new process");
    let command = f
        .ctx
        .tmux
        .run(&["display", "-p", "-t", "=G5:", "#{pane_start_command}"])
        .unwrap();
    assert!(command.contains("claude-opus-5-5-high"), "{command}");
    assert_eq!(
        f.option("G5", "@pitwall_model").as_deref(),
        Some("claude-opus-5-5-high")
    );
}

#[test]
fn repository_settings_are_opt_in_and_noted() {
    let Some(mut f) = fixture(IDLE) else { return };
    let settings = f.work.path().join(".agents/settings.json");
    std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
    std::fs::write(&settings, "{}").unwrap();
    let start_command = |f: &Fixture, name: &str| {
        f.ctx
            .tmux
            .run(&[
                "display",
                "-p",
                "-t",
                &format!("={name}:"),
                "#{pane_start_command}",
            ])
            .unwrap()
    };
    let note = |f: &Fixture, name: &str| f.read(name).note.unwrap_or_default();

    f.start("G6", None);
    assert!(
        !start_command(&f, "G6").contains("--settings"),
        "off by default"
    );
    assert_eq!(f.option("G6", "@pitwall_settings"), None);
    assert!(!note(&f, "G6").contains("settings"));

    f.ctx
        .config
        .kind
        .antigravity
        .as_mut()
        .unwrap()
        .repo_settings = true;
    f.start("G7", Some("gemini-4-neon-medium"));
    let expected = format!(
        "--settings {}",
        pitwall::views::shell_quote(&settings.to_string_lossy())
    );
    assert!(
        start_command(&f, "G7").contains(&expected),
        "{}",
        start_command(&f, "G7")
    );
    let kept = f.option("G7", "@pitwall_settings").unwrap();
    assert_eq!(kept, settings.to_string_lossy());
    assert!(
        note(&f, "G7").ends_with(&format!("runs with the repository's settings {kept}")),
        "{}",
        note(&f, "G7")
    );

    // A restart with no usable saved folder passes the settings of the folder it resolves.
    f.ctx
        .tmux
        .set_session_option("G7", "@pitwall_dir", ".relative/worktree")
        .unwrap();
    restart(&f, "G7");
    let restarted = start_command(&f, "G7");
    assert!(restarted.contains(&expected), "{restarted}");

    // Turned off again, a restart drops the settings and what the session kept of them.
    f.ctx
        .config
        .kind
        .antigravity
        .as_mut()
        .unwrap()
        .repo_settings = false;
    restart(&f, "G7");
    assert!(!start_command(&f, "G7").contains("--settings"));
    assert_eq!(f.option("G7", "@pitwall_settings"), None);
    assert!(!note(&f, "G7").contains("settings"));
}

fn restart(f: &Fixture, name: &str) {
    (kinds::by_name(KIND).unwrap().restart.unwrap())(&f.ctx, name).unwrap();
}

/// G1 made by hand in `dir`, running `command`, with `saved` as its `@pitwall_dir`.
fn by_hand(f: &Fixture, dir: &Path, command: &str, saved: Option<&str>) {
    f.ctx.tmux.new_session("G1", dir, &[], command).unwrap();
    if let Some(saved) = saved {
        f.ctx
            .tmux
            .set_session_option("G1", "@pitwall_dir", saved)
            .unwrap();
    }
}

fn restart_refused(f: &Fixture) -> String {
    (kinds::by_name(KIND).unwrap().restart.unwrap())(&f.ctx, "G1")
        .unwrap_err()
        .to_string()
}

/// Restarted by `restart`, G1 runs in `config.dir` and has it saved.
fn assert_in_config_dir(f: &Fixture) {
    common::wait_for_command(&f.ctx.tmux, "G1", &f.program);
    let path = f.ctx.tmux.pane_format("G1", "#{pane_current_path}");
    assert_eq!(
        PathBuf::from(path.unwrap()).canonicalize().unwrap(),
        f.work.path().canonicalize().unwrap()
    );
    assert_eq!(
        PathBuf::from(f.option("G1", "@pitwall_dir").unwrap()),
        std::path::absolute(f.work.path()).unwrap()
    );
}

#[test]
fn a_live_pane_with_no_saved_folder_restarts_only_in_config_dir() {
    let elsewhere = tempfile::tempdir().unwrap();
    for saved in [None, Some(".relative/worktree")] {
        let Some(f) = fixture(IDLE) else { return };
        by_hand(&f, elsewhere.path(), "exec sleep 600", saved);
        common::wait_for_command(&f.ctx.tmux, "G1", "sleep");
        let err = restart_refused(&f);
        assert!(err.contains("has no saved folder"), "{saved:?}: {err}");
        assert_eq!(f.option("G1", "@pitwall_dir").as_deref(), saved);
        let runs = f.ctx.tmux.pane_format("G1", "#{pane_current_command}");
        assert_eq!(runs.unwrap(), "sleep", "a refusal changes nothing");

        // A server of its own: one whose only session was just killed may be closing.
        let Some(f) = fixture(IDLE) else { return };
        by_hand(&f, f.work.path(), "exec sleep 600", saved);
        common::wait_for_command(&f.ctx.tmux, "G1", "sleep");
        restart(&f, "G1");
        assert_in_config_dir(&f);
    }
}

/// The folder is gone, so what tmux answers names nothing: no proof that it is `config.dir`.
#[test]
fn a_live_pane_whose_path_cannot_be_read_is_not_restarted() {
    let Some(f) = fixture(IDLE) else { return };
    let gone = tempfile::tempdir().unwrap();
    by_hand(&f, gone.path(), "exec sleep 600", None);
    common::wait_for_command(&f.ctx.tmux, "G1", "sleep");
    gone.close().unwrap();
    let err = restart_refused(&f);
    assert!(err.contains("has no saved folder"), "{err}");
}

#[test]
fn a_dead_pane_with_no_saved_folder_restarts_in_config_dir() {
    let Some(f) = fixture(IDLE) else { return };
    let elsewhere = tempfile::tempdir().unwrap();
    by_hand(&f, elsewhere.path(), "true", None);
    assert!(
        (0..100).any(|_| {
            std::thread::sleep(std::time::Duration::from_millis(50));
            f.ctx.tmux.list_panes().unwrap()[0].dead
        }),
        "the pane never died"
    );
    restart(&f, "G1");
    assert_in_config_dir(&f);
}

/// `pitwall start G1 --dir <home>/other` through the real binary, with `<home>/main` as
/// `config.dir` and a tmux that runs `hook` when its arguments hold `on`. In the hook, `$real` is
/// tmux and `$pitwall` this binary, reaching the same server with the real tmux.
fn start_hooked(on: &str, hook: &str) -> Option<(common::Home, std::process::Output)> {
    use std::os::unix::fs::PermissionsExt;
    let found = Command::new("sh").args(["-c", "command -v tmux"]).output();
    let real = String::from_utf8(found.unwrap().stdout).unwrap();
    if real.trim().is_empty() {
        eprintln!("skipped: tmux is not installed");
        return None;
    }
    let home = common::Home::new();
    let root = home.path();
    for dir in ["main", "other"] {
        std::fs::create_dir(root.join(dir)).unwrap();
    }
    home.write_config(&format!(
        "[kind.antigravity]\nprefix = \"G\"\ndir = \"{0}/main\"\ndata_dir = \"{0}\"\n\
         command = \"exec sh -c 'exec sleep 600' {{model}}\"\n",
        root.display()
    ));
    let wrapper = root.join("tmux-hooked");
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nreal='{}'\npitwall='env -u PITWALL_TMUX {} -w {}'\n\
             case \"$*\" in *{on}*) {hook} ;; esac\nexec \"$real\" \"$@\"\n",
            real.trim(),
            env!("CARGO_BIN_EXE_pitwall"),
            common::WS,
        ),
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    let out = home
        .pitwall(&[
            "start",
            "G1",
            "--dir",
            &root.join("other").to_string_lossy(),
        ])
        .env("PITWALL_TMUX", &wrapper)
        // The server's folder is then `config.dir`, what tmux may answer for a pane too new.
        .current_dir(root.join("main"))
        .output()
        .unwrap();
    Some((home, out))
}

/// The restart comes at the first moment there is a session to restart.
#[test]
fn a_restart_during_a_start_keeps_the_folder_of_the_start() {
    let hook = r#""$real" "$@"; made=$?; $pitwall restart G1 > "$0.log" 2>&1; echo $? >> "$0.log"; exit $made"#;
    let Some((home, out)) = start_hooked("new-session", hook) else {
        return;
    };
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{err}");
    let log = std::fs::read_to_string(home.path().join("tmux-hooked.log")).unwrap();
    assert!(log.ends_with("\n0\n"), "the restart worked: {log}");
    let tmux = home.tmux();
    common::wait_for_command(&tmux, "G1", "sleep");
    let other = home.path().join("other");
    let path = tmux.pane_format("G1", "#{pane_current_path}").unwrap();
    assert_eq!(PathBuf::from(path), other);
    let saved = tmux.session_option("G1", "@pitwall_dir").unwrap();
    assert_eq!(saved.map(PathBuf::from), Some(other));
}

#[test]
fn a_start_that_fails_leaves_no_session() {
    let hook = "echo 'respawn pane failed: no luck' >&2; exit 1";
    let Some((home, out)) = start_hooked("respawn-pane", hook) else {
        return;
    };
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success() && err.contains("no luck"), "{err}");
    assert!(!home.tmux().has_session("G1").unwrap());
}
