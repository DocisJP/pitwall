//! The real `pitwall` panel in a pane of a private tmux server.
//!
//! While the panel has handed the terminal to `tmux attach`, every key must reach the attach and
//! none the panel. The real `pitwall` runs as the panel in a pane of an outer private server, with
//! a tmux whose `attach-session` is a byte recorder: it reads the terminal raw and writes what it
//! got to a file. Keys typed into the outer pane must arrive there whole, Ctrl-B first.

mod common;

use std::path::Path;
use std::process::Command;
use std::time::Duration;

use pitwall::config::Config;
use pitwall::tmux::Tmux;

struct Servers {
    agents: Tmux,
    host: Tmux,
}

impl Drop for Servers {
    #[expect(
        clippy::let_underscore_must_use,
        reason = "best-effort cleanup: the server may already be gone"
    )]
    fn drop(&mut self) {
        let _ = self.agents.run(&["kill-server"]);
        let _ = self.host.run(&["kill-server"]);
    }
}

/// A tmux that passes every call to the real one except an attach, which records what it reads.
fn fake_tmux(dir: &Path, real: &str) -> String {
    let path = dir.join("tmux");
    let record = dir.join("attach.bytes");
    std::fs::write(
        &path,
        format!(
            "#!/usr/bin/env bash\n\
             for a in \"$@\"; do\n\
               if [ \"$a\" = attach-session ]; then stty raw -echo; exec head -c 5 > '{}'; fi\n\
             done\n\
             exec '{real}' \"$@\"\n",
            record.display()
        ),
    )
    .unwrap();
    Command::new("chmod").arg("+x").arg(&path).status().unwrap();
    path.to_string_lossy().into_owned()
}

fn wait_for(what: &str, mut ok: impl FnMut() -> bool) {
    for _ in 0..60 {
        if ok() {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("timed out waiting for {what}");
}

#[test]
fn every_key_reaches_the_attach_and_none_the_panel() {
    let Ok(real) = which_tmux() else {
        eprintln!("skipped: tmux is not installed");
        return;
    };
    let home = common::Home::new();
    let dir = home.path();
    let s = Servers {
        agents: home.tmux(),
        host: Tmux::new(&dir.join("host").to_string_lossy()).unwrap(),
    };
    s.agents
        .run(&["new-session", "-d", "-s", "E1", "sleep 600"])
        .unwrap();
    write_config(&home);
    let tmux = fake_tmux(dir, &real);

    let mut panel = vec![
        "new-session".to_string(),
        "-d".into(),
        "-x".into(),
        "100".into(),
        "-y".into(),
        "30".into(),
        "-s".into(),
        "host".into(),
    ];
    panel.extend(home.pitwall_argv(
        common::BIN,
        &["TMUX"],
        &[
            &format!("PITWALL_TMUX={tmux}"),
            "PITWALL_CLAUDE_CMD=sleep 600",
        ],
    ));
    s.host.run(&panel).unwrap();
    let screen = || s.host.run(&["capture-pane", "-p", "-t", "=host:"]).unwrap();
    wait_for("the panel to list E1", || screen().contains("E1"));

    s.host.run(&["send-keys", "-t", "=host:", "Enter"]).unwrap();
    let record = dir.join("attach.bytes");
    wait_for("the attach to start", || record.exists());
    std::thread::sleep(Duration::from_millis(300));
    for key in ["C-b", "d", "x", "y", "z"] {
        s.host.run(&["send-keys", "-t", "=host:", key]).unwrap();
        std::thread::sleep(Duration::from_millis(150));
    }
    wait_for("five bytes at the attach", || {
        std::fs::metadata(&record).is_ok_and(|m| m.len() >= 5)
    });
    assert_eq!(std::fs::read(&record).unwrap(), b"\x02dxyz");
    // The attach ended, so the panel is back, and it took none of those keys: no popup, no mark.
    wait_for("the panel to come back", || screen().contains("read "));
    let back = screen();
    assert!(!back.contains("actions"), "{back}");
}

/// The built-in setup with its claude folder in the temp home, as the workspace's config.
fn write_config(home: &common::Home) {
    let config = Config::builtin(home.path(), Some(home.path().join("claude")));
    home.write_config(&toml::to_string(&config).unwrap());
}

fn which_tmux() -> Result<String, ()> {
    let out = Command::new("sh")
        .args(["-c", "command -v tmux"])
        .output()
        .map_err(drop)?;
    let path = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if path.is_empty() { Err(()) } else { Ok(path) }
}

/// A panel whose `pitwall` file is installed again says so in its header.
#[test]
fn a_panel_from_an_older_install_says_so() {
    if which_tmux().is_err() {
        eprintln!("skipped: tmux is not installed");
        return;
    }
    // Under the target folder, so the binary can be linked rather than copied (a copy held
    // open for writing can make running it fail with "Text file busy").
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let home = common::Home::new();
    let s = Servers {
        agents: home.tmux(),
        host: Tmux::new(&home.path().join("host").to_string_lossy()).unwrap(),
    };
    s.agents
        .run(&["new-session", "-d", "-s", "E1", "sleep 600"])
        .unwrap();
    write_config(&home);
    let pitwall = dir.path().join("pitwall");
    std::fs::hard_link(env!("CARGO_BIN_EXE_pitwall"), &pitwall).unwrap();

    let mut panel: Vec<String> = ["new-session", "-d", "-x", "100", "-y", "30", "-s", "host"]
        .map(String::from)
        .into();
    panel.extend(home.pitwall_argv(
        &pitwall.to_string_lossy(),
        &[],
        &["PITWALL_CLAUDE_CMD=sleep 600"],
    ));
    s.host.run(&panel).unwrap();
    let screen = || s.host.run(&["capture-pane", "-p", "-t", "=host:"]).unwrap();
    wait_for("the panel to list E1", || screen().contains("E1"));
    assert!(!screen().contains("was updated"));

    // As `cargo install` does: a new file written beside it, renamed over the old one.
    let fresh = dir.path().join("pitwall.new");
    std::fs::write(&fresh, b"#!/bin/sh\necho a newer pitwall\n").unwrap();
    std::fs::rename(&fresh, &pitwall).unwrap();
    wait_for("the header to say pitwall was updated", || {
        screen().contains("pitwall was updated: restart with q then pitwall")
    });
}
