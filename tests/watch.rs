//! `pitwall watch` and `pitwall events` through the real binary, on a private tmux server whose
//! agent is a shell stand-in that shows a permission dialog after a moment.

mod common;

use std::process::Command;
use std::time::{Duration, Instant};

#[test]
fn watch_exits_on_a_new_question_and_events_lists_it() {
    if Command::new("tmux").arg("-V").output().is_err() {
        eprintln!("skipped: tmux is not installed");
        return;
    }
    let home = common::Home::new();
    let root = home.path();
    std::fs::create_dir_all(root.join("claude/sessions")).unwrap();
    home.write_config(&format!(
        "[kind.claude]\nprefix = \"E\"\ndir = \"{dir}\"\nconfig_dir = \"{dir}/claude\"\n\
         command = \"claude -n {{name}}\"\nbusy_mark = \"esc to interrupt\"\n",
        dir = root.display(),
    ));
    let tmux = home.tmux();
    tmux.new_session(
        "E1",
        root,
        &[],
        "sleep 3; echo 'Do you want to proceed?'; exec sleep 600",
    )
    .unwrap();
    let pitwall = |args: &[&str]| home.pitwall(args).output().unwrap();

    let started = Instant::now();
    let out = pitwall(&["watch"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "E1: waiting asks: Do you want to proceed?\n"
    );
    assert!(started.elapsed() < Duration::from_secs(20));

    let out = pitwall(&["events"]);
    let log = String::from_utf8_lossy(&out.stdout);
    assert!(
        log.trim_end()
            .ends_with("ago  E1: waiting asks: Do you want to proceed?"),
        "{log}"
    );
}
