//! The opencode kind against a private tmux server, a stand-in that prints a screen, and a
//! database built from the SQL fixture, laid out as opencode 2.5.1 lays it out. Nothing here can
//! reach a real opencode or its data folder.

mod common;

use std::path::Path;
use std::process::{Command, Stdio};

use pitwall::config::Config;
use pitwall::kinds::{self, Ctx, StartArgs};
use pitwall::labels::Labels;
use pitwall::state::{AgentState, Source, State};
use pitwall::tmux::Tmux;

const KIND: &str = "opencode";
const SESSION_OPTION: &str = "@pitwall_session";
const CANARY: &str = "sk-canary-4f9d1c7e-do-not-print";

struct Fixture {
    ctx: Ctx,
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

/// `command` stands in for `opencode --standalone --session {session}`: it prints a screen, then
/// `exec`s a program.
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
        "[tmux]\nsocket = \"{}\"\n\n[kind.opencode]\nprefix = \"O\"\ndir = \"{}\"\n\
         command = \"{}\"\ndata_dir = \"{}\"\n",
        root.path().join("sock").display(),
        work.path().display(),
        command.replace('\\', "\\\\").replace('"', "\\\""),
        data.path().display(),
    );
    let config = Config::from_toml(&text, root.path()).unwrap();
    let tmux = Tmux::new(config.tmux.socket_override().unwrap_or_default()).unwrap();
    Some(Fixture {
        ctx: Ctx::new(config, tmux, Labels::default()),
        work,
        data,
        _root: root,
    })
}

fn sqlite(db: &Path, sql: &str) {
    // On stdin: a script starting with `--` would read as an option.
    let mut child = Command::new("sqlite3")
        .arg(db)
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    std::io::Write::write_all(&mut child.stdin.take().unwrap(), sql.as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// What a test says about one session's row. Times are opencode's milliseconds.
struct Row<'a> {
    busy: Option<i64>,
    idle: Option<i64>,
    outcome: Option<&'a str>,
    cost: f64,
}

/// A turn that ended: idle after busy.
const DONE: Row = Row {
    busy: Some(1000),
    idle: Some(2000),
    outcome: Some("succeeded"),
    cost: 0.0,
};
/// A turn that runs: busy after the last idle.
const RUNNING: Row = Row {
    busy: Some(3000),
    idle: Some(2000),
    outcome: None,
    cost: 0.0,
};

fn sql_value<T: ToString>(v: Option<T>) -> String {
    v.map_or("NULL".into(), |v| format!("'{}'", v.to_string()))
}

impl Fixture {
    fn db(&self) -> std::path::PathBuf {
        self.data.path().join("opencode.db")
    }

    fn schema(&self) {
        let sql = include_str!("fixtures/opencode/schema.sql");
        sqlite(&self.db(), sql);
    }

    fn start(&self, name: &str, model: Option<&str>) {
        self.try_start(name, model).unwrap();
        // Read only once the stand-in prints.
        assert!(
            (0..60).any(|_| {
                std::thread::sleep(std::time::Duration::from_millis(50));
                !self.ctx.tmux.capture(name, 20).unwrap().trim().is_empty()
            }),
            "{name}'s stand-in printed nothing"
        );
    }

    fn try_start(&self, name: &str, model: Option<&str>) -> anyhow::Result<()> {
        (kinds::by_name(KIND).unwrap().start)(
            &self.ctx,
            name,
            &StartArgs {
                model: model.map(str::to_string),
                ..StartArgs::default()
            },
        )
    }

    fn read(&self, name: &str) -> AgentState {
        let panes = self.ctx.tmux.list_panes().unwrap();
        kinds::read_all(&self.ctx, &panes, &[name.to_string()]).remove(0)
    }

    fn option(&self, name: &str, option: &str) -> Option<String> {
        self.ctx.tmux.session_option(name, option).unwrap()
    }

    fn session(&self, name: &str) -> String {
        self.option(name, SESSION_OPTION).expect("a session id")
    }

    /// The row opencode would write for `name`'s session.
    fn insert(&self, name: &str, row: &Row) {
        let id = self.session(name);
        let dir = self.work.path().display();
        sqlite(
            &self.db(),
            &format!(
                "INSERT INTO session_v2 (id, project_id, directory, title, cost, model, \
                 time_created, time_updated, time_busy, time_idle, idle_outcome) VALUES \
                 ('{id}', 'p1', '{dir}', 'Fix the parser', {}, \
                 '{{\"id\":\"small\",\"providerID\":\"acme\"}}', 1, 1, {}, {}, {});",
                row.cost,
                sql_value(row.busy),
                sql_value(row.idle),
                sql_value(row.outcome),
            ),
        );
    }

    fn user(&self, name: &str, seq: i64) {
        self.message(name, "user", seq, "{\"text\":\"do it\"}");
    }

    /// An answer with these parts: `("text", "...")` or `("tool", "...")`.
    fn answer(&self, name: &str, seq: i64, parts: &[(&str, &str)]) {
        let id = format!("msg_{name}_{seq}");
        self.message_as(name, &id, "assistant", seq, "{\"finish\":\"stop\"}");
        for (ordinal, (kind, text)) in parts.iter().enumerate() {
            let data = format!("{{\"type\":\"{kind}\",\"text\":\"{text}\"}}");
            sqlite(
                &self.db(),
                &format!(
                    "INSERT INTO session_part VALUES ('{id}', '{}', {ordinal}, '{kind}', NULL, \
                     1, 1, '{}');",
                    self.session(name),
                    data.replace('\'', "''")
                ),
            );
        }
    }

    fn message(&self, name: &str, kind: &str, seq: i64, data: &str) {
        self.message_as(name, &format!("msg_{name}_{kind}_{seq}"), kind, seq, data);
    }

    fn message_as(&self, name: &str, id: &str, kind: &str, seq: i64, data: &str) {
        sqlite(
            &self.db(),
            &format!(
                "INSERT INTO session_message VALUES ('{id}', '{}', '{kind}', {seq}, 1, 1, '{}');",
                self.session(name),
                data.replace('\'', "''")
            ),
        );
    }

    fn screen_shows(&self, name: &str, text: &str) -> bool {
        (0..40).any(|_| {
            std::thread::sleep(std::time::Duration::from_millis(50));
            self.ctx.tmux.capture(name, 20).unwrap().contains(text)
        })
    }

    fn pid(&self, name: &str) -> u32 {
        self.ctx
            .tmux
            .list_panes()
            .unwrap()
            .into_iter()
            .find(|p| p.session == name)
            .unwrap()
            .pid
    }

    fn start_command(&self, name: &str) -> String {
        self.ctx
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
}

/// What opencode 2.5.1 shows, cut to the lines pitwall reads.
const FOOTER_BUSY: &str = "  ⬝⬝⬝⬝ esc interrupt        shift+tab agents  ctrl+p commands";
const FOOTER_IDLE: &str = "  /w/acme            ctrl+p commands";
const PROMPT: &str = "  ┃  Ask anything… Fix broken tests";
const PERMISSION: &str = "  Permission required\n  △ Run: touch x\n  Allow once   Reject";

/// A stand-in: prints `screen` and stays, like opencode does. The `{session}` is `$0`.
fn standin(screen: &str) -> String {
    let screen = screen.replace('\n', "\\n");
    format!("sh -c 'printf \"{screen}\\n\"; exec cat' {{session}}")
}

#[test]
fn an_idle_row_gives_idle_with_the_last_message_cost_model_and_title() {
    let Some(f) = fixture(&standin(FOOTER_IDLE)) else {
        return;
    };
    f.schema();
    f.start("O1", Some("acme/small"));
    f.insert(
        "O1",
        &Row {
            cost: 0.0123,
            ..DONE
        },
    );
    f.user("O1", 1);
    f.answer("O1", 2, &[("text", "first answer")]);
    f.user("O1", 3);
    f.answer(
        "O1",
        4,
        &[("reasoning", "thinking"), ("text", "Done.\\nterminado #7")],
    );
    let s = f.read("O1");
    assert_eq!(s.state, State::Idle, "{:?}", s.note);
    assert_eq!(s.source, Source::Files);
    assert_eq!(s.last.as_deref(), Some("Done.\nterminado #7"));
    assert_eq!(s.model.as_deref(), Some("small"));
    assert_eq!(s.note, None, "the model is the one asked for");
    assert_eq!(s.on.as_deref(), Some("Fix the parser"));
    assert_eq!(s.session_id, Some(f.session("O1")));
    let cost = s.cost.expect("a cost");
    assert!(cost.estimate, "opencode's own figure is not the bill");
    assert!((cost.usd - 0.0123).abs() < 1e-9);
    assert_eq!(
        f.option("O1", "@pitwall_model").as_deref(),
        Some("acme/small")
    );
}

#[test]
fn two_agents_in_one_folder_read_only_their_own_row() {
    let Some(f) = fixture(&standin(FOOTER_IDLE)) else {
        return;
    };
    f.schema();
    f.start("O1", None);
    f.start("O2", None);
    assert_ne!(f.session("O1"), f.session("O2"));
    for (name, text) in [("O1", "from one"), ("O2", "from two")] {
        f.insert(name, &DONE);
        f.user(name, 1);
        f.answer(name, 2, &[("text", text)]);
    }
    assert_eq!(f.read("O1").last.as_deref(), Some("from one"));
    assert_eq!(f.read("O2").last.as_deref(), Some("from two"));
    assert_eq!(f.read("O1").session_id, Some(f.session("O1")));
}

#[test]
fn a_turn_with_no_words_does_not_repeat_an_older_turns_words() {
    let Some(f) = fixture(&standin(FOOTER_IDLE)) else {
        return;
    };
    f.schema();
    f.start("O1", None);
    f.insert("O1", &DONE);
    f.user("O1", 1);
    f.answer("O1", 2, &[("text", "terminado #1")]);
    f.user("O1", 3);
    f.answer("O1", 4, &[("tool", "ran something")]);
    let s = f.read("O1");
    assert_eq!(s.state, State::Idle);
    assert_eq!(
        s.last, None,
        "«terminado» would be announced again for a turn that never said it"
    );
}

#[test]
fn a_running_row_with_its_busy_mark_works_and_without_it_is_unknown() {
    let Some(busy) = fixture(&standin(&format!("{PROMPT}\n{FOOTER_BUSY}"))) else {
        return;
    };
    busy.schema();
    busy.start("O1", None);
    busy.insert("O1", &RUNNING);
    let s = busy.read("O1");
    assert_eq!(s.state, State::Working, "{:?}", s.note);
    assert_eq!(s.source, Source::Files);

    // The same row on a screen with no busy mark: a killed opencode leaves it running for ever.
    let Some(quiet) = fixture(&standin(FOOTER_IDLE)) else {
        return;
    };
    quiet.schema();
    quiet.start("O1", None);
    quiet.insert("O1", &RUNNING);
    let s = quiet.read("O1");
    let State::Unknown(why) = &s.state else {
        panic!("{:?}", s.state)
    };
    assert!(why.contains("esc interrupt"), "{why}");
}

#[test]
fn another_session_in_the_pane_is_unknown_not_idle() {
    // `/new` typed by hand: the row says idle while the screen works.
    let Some(f) = fixture(&standin(&format!("{PROMPT}\n{FOOTER_BUSY}"))) else {
        return;
    };
    f.schema();
    f.start("O1", None);
    f.insert("O1", &DONE);
    let s = f.read("O1");
    let State::Unknown(why) = &s.state else {
        panic!("{:?}", s.state)
    };
    assert!(why.contains("another session"), "{why}");
}

#[test]
fn a_permission_question_waits_though_the_row_says_running_and_is_not_cleared() {
    let Some(f) = fixture(&standin(&format!("{PERMISSION}\n{FOOTER_BUSY}"))) else {
        return;
    };
    f.schema();
    f.start("O1", None);
    f.insert("O1", &RUNNING);
    assert_eq!(f.read("O1").state, State::Waiting);
    let pid = f.pid("O1");
    let session = f.session("O1");
    let err = (kinds::by_name(KIND).unwrap().clear.unwrap())(&f.ctx, "O1")
        .unwrap_err()
        .to_string();
    assert!(err.contains("approval"), "{err}");
    assert_eq!(f.pid("O1"), pid, "not restarted");
    assert_eq!(f.session("O1"), session);
}

#[test]
fn no_row_yet_is_idle_only_at_the_prompt() {
    let Some(f) = fixture(&standin(&format!("{PROMPT}\n{FOOTER_IDLE}"))) else {
        return;
    };
    f.schema();
    f.start("O1", None);
    let s = f.read("O1");
    assert_eq!(s.state, State::Idle, "{:?}", s.note);
    assert_eq!(s.source, Source::Screen);

    let Some(plain) = fixture(&standin("# ls")) else {
        return;
    };
    plain.schema();
    plain.start("O1", None);
    assert!(matches!(plain.read("O1").state, State::Unknown(_)));
}

#[test]
fn a_database_that_cannot_be_read_falls_back_to_the_screen_never_to_idle() {
    // No file at all. The prompt is on screen, as at a fresh start: it is the database that
    // cannot be read, so it proves nothing.
    let Some(f) = fixture(&standin(&format!("{PROMPT}\n{FOOTER_IDLE}"))) else {
        return;
    };
    f.start("O1", None);
    let s = f.read("O1");
    let State::Unknown(why) = &s.state else {
        panic!("{:?}", s.state)
    };
    assert!(why.contains("opencode.db"), "{why}");

    // A release that renamed a column: the row cannot be told from an idle one.
    f.schema();
    f.insert("O1", &DONE);
    assert_eq!(f.read("O1").state, State::Idle, "intact");
    sqlite(
        &f.db(),
        "ALTER TABLE session_v2 RENAME COLUMN idle_outcome TO outcome;",
    );
    let s = f.read("O1");
    assert!(matches!(s.state, State::Unknown(_)), "{:?}", s.state);

    // The screen still says what it can.
    let Some(busy) = fixture(&standin(FOOTER_BUSY)) else {
        return;
    };
    busy.schema();
    busy.start("O1", None);
    busy.insert("O1", &RUNNING);
    sqlite(
        &busy.db(),
        "ALTER TABLE session_v2 RENAME COLUMN time_busy TO busy;",
    );
    let s = busy.read("O1");
    assert_eq!(s.state, State::Working);
    assert_eq!(s.source, Source::Screen);
}

#[test]
fn a_session_id_set_by_hand_is_never_put_in_a_query() {
    let Some(f) = fixture(&standin(FOOTER_IDLE)) else {
        return;
    };
    f.schema();
    f.start("O1", None);
    f.insert("O1", &DONE);
    for hostile in [
        "x' OR '1'='1",
        "ses_a'; DROP TABLE session_v2; --",
        "ses_a' UNION SELECT secret, 1, 1, 1, 1, 1 FROM credential --",
    ] {
        f.ctx
            .tmux
            .set_session_option("O1", SESSION_OPTION, hostile)
            .unwrap();
        let s = f.read("O1");
        assert!(
            matches!(s.state, State::Unknown(_)),
            "{hostile}: {:?}",
            s.state
        );
        let shown = format!("{s:?}");
        assert!(!shown.contains(CANARY), "{shown}");
    }
    let rows = Command::new("sqlite3")
        .arg(f.db())
        .arg("SELECT count(*) FROM session_v2")
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&rows.stdout).trim(), "1");
}

#[test]
fn the_credential_table_is_never_read() {
    let Some(f) = fixture(&standin(FOOTER_IDLE)) else {
        return;
    };
    f.schema();
    f.start("O1", None);
    f.insert("O1", &DONE);
    f.user("O1", 1);
    f.answer("O1", 2, &[("text", "hello")]);
    // Whatever a row of every table pitwall reads holds, the secret is not in the output.
    let s = f.read("O1");
    let shown = format!("{s:?} {}", serde_json::to_string(&s).unwrap());
    assert!(!shown.contains(CANARY), "{shown}");
    assert!(!shown.contains("credential"), "{shown}");
    // And a database whose credential table is gone reads the same.
    sqlite(&f.db(), "DROP TABLE credential;");
    assert_eq!(f.read("O1").last.as_deref(), Some("hello"));
}

#[test]
fn a_huge_message_is_cut_before_it_reaches_pitwall() {
    let Some(f) = fixture(&standin(FOOTER_IDLE)) else {
        return;
    };
    f.schema();
    f.start("O1", None);
    f.insert("O1", &DONE);
    f.user("O1", 1);
    f.message_as("O1", "msg_big", "assistant", 2, "{}");
    sqlite(
        &f.db(),
        &format!(
            "INSERT INTO session_part VALUES ('msg_big', '{}', 0, 'text', NULL, 1, 1, \
             json_object('type', 'text', 'text', replace(hex(zeroblob(3000000)), '00', 'x')));",
            f.session("O1")
        ),
    );
    let started = std::time::Instant::now();
    let s = f.read("O1");
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
    assert_eq!(s.state, State::Idle, "{:?}", s.note);
    let last = s.last.expect("a cut message");
    assert!(last.chars().count() <= 4000, "{}", last.len());
    assert!(last.starts_with("xxxx"));
}

#[test]
fn start_sets_the_model_variable_and_a_session_of_its_own() {
    let cmd = "sh -c 'printf \"id=%s model=%s\\n\" \"$0\" \"${OPENCODE_MODEL-unset}\"; exec cat' {session}";
    let Some(f) = fixture(cmd) else { return };
    f.start("O1", Some("acme/small"));
    f.start("O2", None);
    let (one, two) = (f.session("O1"), f.session("O2"));
    assert!(one.starts_with("ses_") && one.len() == 30, "{one}");
    assert_ne!(one, two);
    assert!(f.screen_shows("O1", &format!("id={one} model=acme/small")));
    assert!(f.screen_shows("O2", &format!("id={two} model=unset")));
    assert_eq!(f.option("O2", "@pitwall_model"), None);
    assert_eq!(
        f.option("O1", "@pitwall_dir")
            .map(std::path::PathBuf::from)
            .as_deref(),
        Some(f.work.path())
    );
}

#[test]
fn start_refuses_what_opencode_cannot_do() {
    let Some(f) = fixture(&standin(FOOTER_IDLE)) else {
        return;
    };
    for bad in ["x; touch /tmp/pwned", "", "a b"] {
        assert!(f.try_start("O1", Some(bad)).is_err(), "{bad:?}");
        assert!(!f.ctx.tmux.has_session("O1").unwrap_or(false));
    }
    let err = (kinds::by_name(KIND).unwrap().start)(
        &f.ctx,
        "O1",
        &StartArgs {
            effort: Some("high".into()),
            ..StartArgs::default()
        },
    )
    .unwrap_err();
    assert!(err.to_string().contains("effort"), "{err}");
    assert!(!f.ctx.tmux.has_session("O1").unwrap_or(false));
}

#[test]
fn clear_restarts_in_a_new_session_and_keeps_folder_and_model() {
    let Some(f) = fixture(&standin(FOOTER_IDLE)) else {
        return;
    };
    f.schema();
    f.start("O1", Some("acme/small"));
    f.insert("O1", &DONE);
    f.user("O1", 1);
    f.answer("O1", 2, &[("text", "old conversation")]);
    let (pid, old) = (f.pid("O1"), f.session("O1"));
    assert_eq!(f.read("O1").state, State::Idle);

    (kinds::by_name(KIND).unwrap().clear.unwrap())(&f.ctx, "O1").unwrap();
    assert_ne!(f.pid("O1"), pid, "a new process");
    let new = f.session("O1");
    assert_ne!(new, old);
    assert!(
        f.start_command("O1").contains(&new),
        "{}",
        f.start_command("O1")
    );
    assert!(!f.start_command("O1").contains(&old));
    assert_eq!(
        f.option("O1", "@pitwall_model").as_deref(),
        Some("acme/small")
    );
    assert_eq!(
        f.option("O1", "@pitwall_dir")
            .map(std::path::PathBuf::from)
            .as_deref(),
        Some(f.work.path())
    );
    // The old conversation is not the new agent's: no row yet, so no last message.
    assert!(f.screen_shows("O1", "/w/acme"));
    assert_eq!(f.read("O1").last, None);
}

#[test]
fn clear_is_refused_for_a_working_agent_and_restart_is_not() {
    let Some(f) = fixture(&standin(&format!("{PROMPT}\n{FOOTER_BUSY}"))) else {
        return;
    };
    f.schema();
    f.start("O1", None);
    f.insert("O1", &RUNNING);
    let (pid, session) = (f.pid("O1"), f.session("O1"));
    let err = (kinds::by_name(KIND).unwrap().clear.unwrap())(&f.ctx, "O1")
        .unwrap_err()
        .to_string();
    assert!(err.contains("mid turn"), "{err}");
    assert_eq!((f.pid("O1"), f.session("O1")), (pid, session));

    (kinds::by_name(KIND).unwrap().restart.unwrap())(&f.ctx, "O1").unwrap();
    assert_ne!(f.pid("O1"), pid);
}

#[test]
fn a_model_that_opencode_did_not_take_is_said() {
    let Some(f) = fixture(&standin(FOOTER_IDLE)) else {
        return;
    };
    f.schema();
    // The row says acme/small; the agent was asked for another one, as when opencode's own
    // config does not read OPENCODE_MODEL.
    f.start("O1", Some("acme/large"));
    f.insert("O1", &DONE);
    let s = f.read("O1");
    let note = s.note.expect("a note");
    assert!(
        note.contains("acme/large") && note.contains("OPENCODE_MODEL"),
        "{note}"
    );
}

#[test]
fn a_session_started_by_hand_is_never_idle() {
    let Some(f) = fixture(&standin(FOOTER_IDLE)) else {
        return;
    };
    f.schema();
    f.ctx
        .tmux
        .new_session("O9", f.work.path(), &[], "cat")
        .unwrap();
    common::wait_for_command(&f.ctx.tmux, "O9", "cat");
    let s = f.read("O9");
    let State::Unknown(why) = &s.state else {
        panic!("{:?}", s.state)
    };
    assert!(why.contains("session id"), "{why}");
}

#[test]
fn an_exited_agent_is_stopped_with_how_to_start_it() {
    let Some(f) = fixture("sh -c 'exit 0' {session}") else {
        return;
    };
    f.try_start("O1", None).unwrap();
    assert!((0..60).any(|_| {
        std::thread::sleep(std::time::Duration::from_millis(50));
        f.read("O1").state == State::Stopped && f.read("O1").note.is_some()
    }));
    assert!(f.read("O1").note.unwrap().contains("restart O1"));
}

/// A `tmux` that fails `respawn-pane`, as a restart cut short does, and runs everything else.
fn tmux_that_fails_to_respawn(dir: &Path) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let real = Command::new("sh")
        .args(["-c", "command -v tmux"])
        .output()
        .unwrap()
        .stdout;
    let real = String::from_utf8_lossy(&real).trim().to_string();
    let script = dir.join("tmux-wrapper");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nfor a in \"$@\"; do\n  [ \"$a\" = respawn-pane ] && {{ echo cut short >&2; exit 1; }}\n\
             done\nexec {real} \"$@\"\n"
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    script
}

#[test]
fn a_restart_cut_short_leaves_no_idle_proof_from_the_old_session() {
    let home = common::Home::new();
    if Command::new("sqlite3").arg("-version").output().is_err() {
        return;
    }
    let root = home.path().to_path_buf();
    std::fs::create_dir_all(root.join("work")).unwrap();
    std::fs::create_dir_all(root.join("data")).unwrap();
    let standin = standin(FOOTER_IDLE).replace('"', "\\\"");
    home.write_config(&format!(
        "[kind.opencode]\nprefix = \"O\"\ndir = \"{r}/work\"\ndata_dir = \"{r}/data\"\n\
         command = \"{standin}\"\n",
        r = root.display()
    ));
    let tmux = home.tmux();
    let run = |args: &[&str], wrapper: Option<&Path>| {
        let mut cmd = home.pitwall(args);
        if let Some(w) = wrapper {
            cmd.env("PITWALL_TMUX", w);
        }
        cmd.output().unwrap()
    };
    let started = run(&["start", "O1"], None);
    assert!(started.status.success(), "{started:?}");
    let old = tmux.session_option("O1", SESSION_OPTION).unwrap().unwrap();
    sqlite(
        &root.join("data/opencode.db"),
        &format!(
            "{}\nINSERT INTO session_v2 (id, project_id, directory, cost, time_created, \
             time_updated, time_busy, time_idle, idle_outcome) \
             VALUES ('{old}', 'p', '/x', 0, 1, 1, 1000, 2000, 'succeeded');",
            include_str!("fixtures/opencode/schema.sql")
        ),
    );
    let state = |wrapper: Option<&Path>| {
        let out = run(&["snapshot", "--json"], wrapper);
        let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        json["agents"][0]["state"].as_str().unwrap().to_string()
    };
    assert!(
        (0..40).any(|_| {
            std::thread::sleep(std::time::Duration::from_millis(50));
            state(None) == "idle"
        }),
        "the old session's row is idle proof while it is the session"
    );

    let wrapper = tmux_that_fails_to_respawn(&root);
    let restart = run(&["restart", "O1"], Some(&wrapper));
    assert!(!restart.status.success(), "the respawn was meant to fail");
    let now = tmux.session_option("O1", SESSION_OPTION).unwrap().unwrap();
    assert_ne!(now, old, "the new id is kept before the respawn");
    assert_ne!(
        state(None),
        "idle",
        "the old row is not proof for the session that was about to start"
    );
    let clear = run(&["clear", "O1"], None);
    assert!(!clear.status.success(), "clear went ahead on no proof");
}
