//! The claude kind against a private tmux server and a temp Claude config folder built from the
//! fixtures. Nothing here can reach the real agents or the real `~/.claude`.

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;

use pitwall::config::Config;
use pitwall::kinds::{self, Ctx, StartArgs};
use pitwall::labels::Labels;
use pitwall::state::{Source, State};
use pitwall::tmux::Tmux;

struct Fixture {
    ctx: Ctx,
    config_dir: PathBuf,
    work: tempfile::TempDir,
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

/// `command` stands in for `claude -n {name}`; it must keep the pane's process id, so it execs.
fn fixture(command: &str) -> Option<Fixture> {
    if Command::new("tmux").arg("-V").output().is_err() {
        eprintln!("skipped: tmux is not installed");
        return None;
    }
    let root = tempfile::tempdir().unwrap();
    let config_dir = root.path().join("claude");
    copy_dir(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/claude"),
        &config_dir,
    );
    let work = tempfile::tempdir().unwrap();
    let mut config = Config::builtin(root.path(), Some(config_dir.clone()));
    config.tmux.socket = Some(root.path().join("sock").to_string_lossy().into_owned());
    let claude = config.kind.claude.as_mut().unwrap();
    claude.dir = work.path().to_path_buf();
    claude.command = command.into();
    let tmux = Tmux::new(config.tmux.socket_override().unwrap_or_default()).unwrap();
    Some(Fixture {
        ctx: Ctx::new(config, tmux, Labels::default()),
        config_dir,
        work,
        _root: root,
    })
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

const CLAUDE: &str = "claude";

impl Fixture {
    fn start(&self, name: &str, dir: Option<PathBuf>) {
        (kinds::by_name(CLAUDE).unwrap().start)(
            &self.ctx,
            name,
            &StartArgs {
                dir,
                ..StartArgs::default()
            },
        )
        .unwrap();
    }

    fn pane_pid(&self, name: &str) -> u32 {
        self.ctx
            .tmux
            .list_panes()
            .unwrap()
            .into_iter()
            .find(|p| p.session == name)
            .unwrap()
            .pid
    }

    /// Makes the agent's pane look like a Claude session described by a fixture session file.
    fn bind_session_file(&self, name: &str, fixture_pid: u32) {
        let sessions = self.config_dir.join("sessions");
        std::fs::copy(
            sessions.join(format!("{fixture_pid}.json")),
            sessions.join(format!("{}.json", self.pane_pid(name))),
        )
        .unwrap();
    }

    fn read(&self, name: &str) -> pitwall::state::AgentState {
        let panes = self.ctx.tmux.list_panes().unwrap();
        kinds::read_all(&self.ctx, &panes, &[name.to_string()]).remove(0)
    }

    fn screen_shows(&self, name: &str, text: &str) -> bool {
        (0..40).any(|_| {
            std::thread::sleep(std::time::Duration::from_millis(50));
            self.ctx.tmux.capture(name, 20).unwrap().contains(text)
        })
    }
}

const SLEEP: &str = "sh -c 'exec sleep 600' {name}";

#[test]
fn start_passes_the_config_dir_and_keeps_the_folder() {
    let Some(f) = fixture(SLEEP) else { return };
    f.start("E1", None);
    let env = f
        .ctx
        .tmux
        .run(&["show-environment", "-t", "=E1", "CLAUDE_CONFIG_DIR"])
        .unwrap();
    assert_eq!(
        env.trim(),
        format!("CLAUDE_CONFIG_DIR={}", f.config_dir.display())
    );
    assert_eq!(
        f.ctx
            .tmux
            .session_option("E1", "status")
            .unwrap()
            .as_deref(),
        Some("off")
    );
    let dir = f
        .ctx
        .tmux
        .session_option("E1", "@pitwall_dir")
        .unwrap()
        .unwrap();
    assert_eq!(Path::new(&dir), f.work.path());

    let again = (kinds::by_name(CLAUDE).unwrap().start)(&f.ctx, "E1", &StartArgs::default());
    assert!(again.unwrap_err().to_string().contains("already runs"));
}

#[test]
fn a_missing_folder_is_refused() {
    let Some(f) = fixture(SLEEP) else { return };
    let args = StartArgs {
        dir: Some("/nonexistent/pitwall".into()),
        ..StartArgs::default()
    };
    let err = (kinds::by_name(CLAUDE).unwrap().start)(&f.ctx, "E1", &args).unwrap_err();
    assert!(err.to_string().contains("not a folder"), "{err}");
    assert!(!f.ctx.tmux.has_session("E1").unwrap());
}

#[test]
fn reads_state_message_prompt_and_cost_from_the_files() {
    let Some(f) = fixture(SLEEP) else { return };
    f.start("E9", None);
    f.bind_session_file("E9", 4242);
    let s = f.read("E9");
    assert_eq!(s.state, State::Working);
    assert_eq!(s.source, Source::Files);
    assert_eq!(
        s.on.as_deref(),
        Some("Brief for E9: plan the widget sweep. Plan only.")
    );
    assert_eq!(
        s.last.as_deref(),
        Some("Plan written to PLAN.md.\nThree questions are open.")
    );
    assert_eq!(
        s.session_id.as_deref(),
        Some("11111111-aaaa-4bbb-8ccc-000000000001")
    );
    let cost = s.cost.unwrap();
    assert!(cost.estimate);
    // The main transcript (see transcript.rs) plus the Haiku subagent's million input tokens.
    let expected = (1000.0 * 4.0 + 100.0 * 20.0 + 2000.0 * 5.0) / 1e6
        + (10.0 * 4.0 + 50.0 * 20.0 + 5000.0 * 0.2) / 1e6
        + (5.0 * 4.0 + 5.0 * 20.0 + 300.0 * 8.0) / 1e6
        + 0.10;
    assert!(
        (cost.usd - expected).abs() < 1e-9,
        "{} vs {expected}",
        cost.usd
    );
    assert!(s.note.unwrap().contains("claude-unknown-9"));
}

#[test]
fn a_label_wins_over_the_first_prompt() {
    let Some(mut f) = fixture(SLEEP) else { return };
    f.start("E9", None);
    f.bind_session_file("E9", 4242);
    f.ctx.labels.set("E9", "widget sweep, round two");
    assert_eq!(f.read("E9").on.as_deref(), Some("widget sweep, round two"));
}

#[test]
fn without_a_session_file_the_screen_decides_and_says_so() {
    let Some(f) = fixture("sh -c 'echo esc to interrupt; exec sleep 600' {name}") else {
        return;
    };
    f.start("E1", None);
    assert!(f.screen_shows("E1", "esc to interrupt"));
    let s = f.read("E1");
    assert_eq!(s.state, State::Working);
    assert_eq!(s.source, Source::Screen);
    assert!(
        s.note.unwrap().contains("sessions/"),
        "the note names the file that was missing"
    );
}

#[test]
fn a_permission_dialog_at_the_bottom_is_waiting_even_when_the_file_says_idle() {
    let Some(f) = fixture("sh -c 'echo \"Do you want to proceed?\"; exec sleep 600' {name}") else {
        return;
    };
    f.start("E6", None);
    f.bind_session_file("E6", 4245);
    assert!(f.screen_shows("E6", "Do you want to proceed?"));
    let s = f.read("E6");
    assert_eq!(s.state, State::Waiting);
    assert_eq!(s.source, Source::Files);
    assert_eq!(s.note.as_deref(), Some("asks: Do you want to proceed?"));
}

#[test]
fn a_session_without_a_transcript_keeps_its_state() {
    let Some(f) = fixture(SLEEP) else { return };
    f.start("E6", None);
    f.bind_session_file("E6", 4245);
    let s = f.read("E6");
    assert_eq!(s.state, State::Idle);
    assert_eq!(s.source, Source::Files);
    assert!(s.note.unwrap().contains("no transcript"));
}

/// The transcript has a model with no price, so the row has two things to say.
#[test]
fn a_background_shell_after_the_turn_is_idle_and_noted() {
    let Some(f) = fixture(SLEEP) else { return };
    f.start("E5", None);
    f.bind_session_file("E5", 4246);
    let s = f.read("E5");
    assert_eq!(s.state, State::Idle);
    assert_eq!(s.source, Source::Files);
    let note = s.note.unwrap();
    assert!(note.contains("a background shell still runs"), "{note}");
    assert!(note.contains("claude-unknown-9"), "{note}");
}

#[test]
fn clear_types_into_an_idle_engineer_and_refuses_a_busy_one() {
    let Some(f) = fixture("sh -c 'exec cat' {name}") else {
        return;
    };
    let clear = kinds::by_name(CLAUDE).unwrap().clear.unwrap();

    f.start("E8", None);
    common::wait_for_command(&f.ctx.tmux, "E8", "cat");
    f.bind_session_file("E8", 4243);
    clear(&f.ctx, "E8").unwrap();
    assert!(f.screen_shows("E8", "/clear"));

    f.start("E9", None);
    common::wait_for_command(&f.ctx.tmux, "E9", "cat");
    f.bind_session_file("E9", 4242);
    let err = clear(&f.ctx, "E9").unwrap_err().to_string();
    assert!(err.contains("mid turn"), "{err}");
    assert!(!f.ctx.tmux.capture("E9", 20).unwrap().contains("/clear"));
}

#[test]
fn clear_refuses_when_the_state_is_unknown() {
    let Some(f) = fixture("sh -c 'exec cat' {name}") else {
        return;
    };
    f.start("E7", None);
    f.bind_session_file("E7", 4244);
    let err = (kinds::by_name(CLAUDE).unwrap().clear.unwrap())(&f.ctx, "E7").unwrap_err();
    assert!(err.to_string().contains("cannot tell"), "{err}");
}

#[test]
fn restart_keeps_the_agents_own_folder() {
    let Some(f) = fixture(SLEEP) else { return };
    let own = tempfile::tempdir().unwrap();
    f.start("E1", Some(own.path().to_path_buf()));
    let before = f.pane_pid("E1");
    (kinds::by_name(CLAUDE).unwrap().restart.unwrap())(&f.ctx, "E1").unwrap();
    assert_ne!(f.pane_pid("E1"), before, "a new process");
    common::wait_for_command(&f.ctx.tmux, "E1", "sleep");
    let path = f
        .ctx
        .tmux
        .run(&["display", "-p", "-t", "=E1:", "#{pane_current_path}"])
        .unwrap();
    assert_eq!(
        std::fs::canonicalize(path.trim()).unwrap(),
        std::fs::canonicalize(own.path()).unwrap()
    );
}

#[test]
fn a_dead_pane_reads_as_stopped_with_a_note() {
    let Some(f) = fixture("true") else { return };
    // The {name} check runs on config files; a Config built in code can use a bare command.
    f.start("E1", None);
    let dead = (0..40).any(|_| {
        std::thread::sleep(std::time::Duration::from_millis(50));
        f.ctx
            .tmux
            .list_panes()
            .unwrap()
            .iter()
            .any(|p| p.session == "E1" && p.dead)
    });
    assert!(dead);
    let s = f.read("E1");
    assert_eq!(s.state, State::Stopped);
    assert!(s.note.unwrap().contains("pitwall restart E1"));
}

#[test]
fn start_revives_a_stopped_dead_pane_session() {
    let Some(mut f) = fixture("true") else { return };
    f.start("E1", None);
    let dead = (0..40).any(|_| {
        std::thread::sleep(std::time::Duration::from_millis(50));
        f.ctx
            .tmux
            .list_panes()
            .unwrap()
            .iter()
            .any(|p| p.session == "E1" && p.dead)
    });
    assert!(dead, "E1 pane should exit and stay dead");

    // Invalid `--dir` must fail without destroying the dead session.
    let bad = kinds::start_if_missing(
        &f.ctx,
        "E1",
        &StartArgs {
            dir: Some(PathBuf::from("/nonexistent/pitwall-dir")),
            ..StartArgs::default()
        },
    );
    assert!(bad.is_err());
    assert!(f.ctx.tmux.has_session("E1").unwrap());

    // Switch command to a long-lived process and call `start_if_missing`: a dead pane is stopped,
    // so starting it must revive the session rather than claiming it already runs.
    f.ctx.config.kind.claude.as_mut().unwrap().command = SLEEP.into();
    let started = kinds::start_if_missing(&f.ctx, "E1", &StartArgs::default()).unwrap();
    assert!(started, "start_if_missing must revive a dead-pane session");
    let pane = f
        .ctx
        .tmux
        .list_panes()
        .unwrap()
        .into_iter()
        .find(|p| p.session == "E1")
        .unwrap();
    assert!(!pane.dead, "revived E1 pane must be alive");
    let saved_dir = f
        .ctx
        .tmux
        .session_option("E1", "@pitwall_dir")
        .unwrap()
        .unwrap();
    assert!(
        PathBuf::from(&saved_dir).is_absolute(),
        "@pitwall_dir must be stored as an absolute path: {saved_dir}"
    );
}

#[test]
fn status_lists_running_and_labelled_agents_in_order() {
    let Some(mut f) = fixture(SLEEP) else { return };
    f.start("E10", None);
    f.start("E2", None);
    f.ctx
        .tmux
        .new_session("scratch", f.work.path(), &[], "sleep 600")
        .unwrap();
    f.ctx.labels.set("E5", "parked");
    let panes = f.ctx.tmux.list_panes().unwrap();
    let names = kinds::agent_names(&f.ctx, &panes, &[]).unwrap();
    assert_eq!(names, ["E2", "E5", "E10"]);
    let rows = kinds::read_all(&f.ctx, &panes, &names);
    assert_eq!(rows[1].state, State::Stopped);
    assert_eq!(rows[1].on.as_deref(), Some("parked"));
}

/// `sh -c` takes the words after the script as `$0 $1 …`, so the placeholders land in the
/// pane's start command without changing what runs.
const SLEEP_WITH_MODEL: &str = "sh -c 'exec sleep 600' {name} {model} {effort}";

fn start_command(f: &Fixture, name: &str) -> String {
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
}

#[test]
fn the_model_flag_wins_over_the_default_and_restart_keeps_it() {
    let Some(mut f) = fixture(SLEEP_WITH_MODEL) else {
        return;
    };
    let claude = f.ctx.config.kind.claude.as_mut().unwrap();
    claude.model = Some("opus".into());
    claude.effort = Some("high".into());
    let start = kinds::by_name(CLAUDE).unwrap().start;
    start(&f.ctx, "E1", &StartArgs::default()).unwrap();
    start(
        &f.ctx,
        "E2",
        &StartArgs {
            model: Some("sonnet".into()),
            effort: Some("xhigh".into()),
            ..StartArgs::default()
        },
    )
    .unwrap();
    assert!(
        start_command(&f, "E1").contains("E1 opus high"),
        "{}",
        start_command(&f, "E1")
    );
    assert!(
        start_command(&f, "E2").contains("E2 sonnet xhigh"),
        "{}",
        start_command(&f, "E2")
    );

    let before = f.pane_pid("E2");
    (kinds::by_name(CLAUDE).unwrap().restart.unwrap())(&f.ctx, "E2").unwrap();
    assert_ne!(f.pane_pid("E2"), before, "a new process");
    assert!(
        start_command(&f, "E2").contains("E2 sonnet xhigh"),
        "{}",
        start_command(&f, "E2")
    );
    assert_eq!(
        f.ctx
            .tmux
            .session_option("E2", "@pitwall_model")
            .unwrap()
            .as_deref(),
        Some("sonnet")
    );
    assert_eq!(
        f.ctx
            .tmux
            .session_option("E2", "@pitwall_effort")
            .unwrap()
            .as_deref(),
        Some("xhigh")
    );
}

#[test]
fn status_shows_the_kept_model_before_the_transcripts() {
    let Some(f) = fixture(SLEEP_WITH_MODEL) else {
        return;
    };
    (kinds::by_name(CLAUDE).unwrap().start)(
        &f.ctx,
        "E9",
        &StartArgs {
            model: Some("haiku".into()),
            effort: Some("low".into()),
            ..StartArgs::default()
        },
    )
    .unwrap();
    f.bind_session_file("E9", 4242);
    assert_eq!(f.read("E9").model.as_deref(), Some("haiku"));
}

#[test]
fn without_placeholders_no_model_is_kept_and_the_transcript_names_it() {
    let Some(f) = fixture(SLEEP) else { return };
    f.start("E9", None);
    f.bind_session_file("E9", 4242);
    assert!(
        f.ctx
            .tmux
            .session_option("E9", "@pitwall_model")
            .unwrap()
            .is_none()
    );
    assert!(f.read("E9").model.is_some());
    let err = (kinds::by_name(CLAUDE).unwrap().start)(
        &f.ctx,
        "E8",
        &StartArgs {
            model: Some("opus".into()),
            ..StartArgs::default()
        },
    )
    .unwrap_err();
    assert!(err.to_string().contains("{model}"), "{err}");
    assert!(!f.ctx.tmux.has_session("E8").unwrap());
}
