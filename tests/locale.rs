//! A host with no UTF-8 locale (`LANG` and `LC_ALL` unset, or C, or POSIX), outside tmux: tmux
//! then prints every byte outside printable ASCII as `_`, tabs between format fields included,
//! unless the client is marked UTF-8. Every agent must still start, list and stop.

mod common;

use std::process::{Command, Output};

use common::{BIN, Home, LOCALE, WS};

fn config(home: &Home) -> String {
    let p = |s: &str| home.path().join(s).to_string_lossy().into_owned();
    format!(
        r#"[kind.claude]
prefix = "E"
dir = "{dir}"
config_dir = "{claude}"
command = "claude -n {{name}}"
busy_mark = "esc to interrupt"
"#,
        dir = p(""),
        claude = p("claude"),
    )
}

/// `pitwall -w <WS> <args>` with `locale` as `LC_ALL`, or with no locale variable at all.
fn run(home: &Home, locale: Option<&str>, args: &[&str]) -> Output {
    let mut cmd = Command::new(BIN);
    for k in LOCALE {
        cmd.env_remove(k);
    }
    if let Some(l) = locale {
        cmd.env("LC_ALL", l);
    }
    cmd.args(["-w", WS])
        .args(args)
        .envs(home.env())
        .env("PITWALL_CLAUDE_CMD", "sleep 600")
        .env_remove("TMUX")
        .env_remove("PITWALL_TMUX")
        .env_remove("PITWALL_CONFIG")
        .env_remove("PITWALL_STATE_DIR")
        .env_remove("AG_CONFIG")
        .env_remove("AG_STATE_DIR")
        .output()
        .unwrap()
}

fn ok(args: &[&str], out: &Output) -> String {
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn start_status_and_stop_work_without_a_utf8_locale() {
    if Command::new("tmux").arg("-V").output().is_err() {
        eprintln!("skipped: tmux is not installed");
        return;
    }
    for locale in [None, Some("C"), Some("POSIX")] {
        let home = Home::new();
        std::fs::create_dir_all(home.path().join("claude/sessions")).unwrap();
        home.write_config(&config(&home));
        let tmux = home.tmux();
        let step = |args: &[&str]| ok(args, &run(&home, locale, args));

        step(&["start", "E1"]);
        assert!(tmux.has_session("E1").unwrap(), "{locale:?}: E1 started");
        // `status` reads every pane through one `list-panes` format, whose fields a space separates.
        let status: serde_json::Value = serde_json::from_str(&step(&["status", "--json"]))
            .unwrap_or_else(|e| panic!("{locale:?}: status --json: {e}"));
        let names: Vec<&str> = status
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|r| r["name"].as_str())
            .collect();
        assert!(names.contains(&"E1"), "{locale:?}: {status}");
        step(&["stop", "E1"]);
        assert!(!tmux.has_session("E1").unwrap(), "{locale:?}: E1 stopped");
    }
}
