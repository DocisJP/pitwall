//! The way-back guide on a private tmux server: what it puts on a session, that it puts back
//! exactly what was there, and when the poll takes it off. Nothing here reaches the real agents.

mod common;

use std::process::Command;

use pitwall::guide::{self, Guide};
use pitwall::palette::{NEON_RAIN, Selection};
use pitwall::tmux::Tmux;

struct Server {
    tmux: Tmux,
    home: common::Home,
}

fn server() -> Option<Server> {
    if Command::new("tmux").arg("-V").output().is_err() {
        eprintln!("skipped: tmux is not installed");
        return None;
    }
    let home = common::Home::new();
    let tmux = home.tmux();
    for name in ["E1", "E2"] {
        tmux.run(&["new-session", "-d", "-s", name, "sleep 600"])
            .unwrap();
    }
    Some(Server { tmux, home })
}

/// The built-in setup with its claude folder in the temp home, as the workspace's config.
fn write_config(home: &common::Home) {
    let config = pitwall::config::Config::builtin(home.path(), Some(home.path().join("claude")));
    home.write_config(&toml::to_string(&config).unwrap());
}

fn local(s: &Server, name: &str, option: &str) -> Option<String> {
    s.tmux.local_option(name, option).unwrap()
}

#[test]
fn the_guide_goes_up_and_comes_off_leaving_the_session_as_it_was() {
    let Some(s) = server() else { return };
    // E2 is like a session `pitwall` started: status off of its own.
    s.tmux.set_session_option("E2", "status", "off").unwrap();
    let g = Guide::new(&s.tmux, false, Selection::MONO).unwrap();
    assert_eq!(g.back_keys(), "Ctrl-B d or F12");

    for name in ["E1", "E2"] {
        g.put(&s.tmux, name).unwrap();
        assert_eq!(local(&s, name, "status").as_deref(), Some("on"));
        assert_eq!(local(&s, name, "key-table"), None);
        assert_eq!(local(&s, name, "@pitwall_back").as_deref(), Some("detach"));
        let line = s
            .tmux
            .session_option(name, "status-format[0]")
            .unwrap()
            .unwrap();
        assert!(line.contains("Ctrl-B d or F12 back to the panel"), "{line}");
    }
    let f12 = s.tmux.run(&["list-keys", "-T", "root", "F12"]).unwrap();
    assert!(f12.contains("detach-client"), "{f12}");
    assert!(f12.contains("switch-client -l"), "{f12}");
    assert!(f12.contains("send-keys F12"), "{f12}");

    assert!(guide::take(&s.tmux, "E1").unwrap());
    assert!(guide::take(&s.tmux, "E2").unwrap());
    for option in [
        "key-table",
        "@pitwall_back",
        "status-format",
        "status-style",
        "@pitwall_guide",
    ] {
        assert_eq!(local(&s, "E1", option), None, "{option} on E1");
        assert_eq!(local(&s, "E2", option), None, "{option} on E2");
    }
    assert_eq!(local(&s, "E1", "status"), None);
    assert_eq!(local(&s, "E2", "status").as_deref(), Some("off"));
    assert!(
        !guide::take(&s.tmux, "E1").unwrap(),
        "a second take finds nothing"
    );
}

#[test]
fn a_second_put_keeps_the_first_saved_options() {
    let Some(s) = server() else { return };
    s.tmux.set_session_option("E1", "status", "off").unwrap();
    let g = Guide::new(&s.tmux, false, Selection::MONO).unwrap();
    g.put(&s.tmux, "E1").unwrap();
    g.put(&s.tmux, "E1").unwrap();
    guide::take(&s.tmux, "E1").unwrap();
    assert_eq!(local(&s, "E1", "status").as_deref(), Some("off"));
}

#[test]
fn a_session_with_its_own_status_lines_keeps_them() {
    let Some(s) = server() else { return };
    s.tmux
        .set_session_option("E1", "status-format[0]", "mine")
        .unwrap();
    let g = Guide::new(&s.tmux, false, Selection::MONO).unwrap();
    g.put(&s.tmux, "E1").unwrap();
    assert_eq!(
        s.tmux
            .session_option("E1", "status-format[0]")
            .unwrap()
            .as_deref(),
        Some("mine")
    );
    assert_eq!(local(&s, "E1", "key-table"), None);
    assert_eq!(local(&s, "E1", "@pitwall_back").as_deref(), Some("detach"));
    guide::take(&s.tmux, "E1").unwrap();
    assert_eq!(
        s.tmux
            .session_option("E1", "status-format[0]")
            .unwrap()
            .as_deref(),
        Some("mine")
    );
    assert_eq!(local(&s, "E1", "@pitwall_back"), None);
}

#[test]
fn inside_tmux_the_way_back_is_the_last_session() {
    let Some(s) = server() else { return };
    let g = Guide::new(&s.tmux, true, Selection::MONO).unwrap();
    assert_eq!(g.back_keys(), "Ctrl-B L or F12");
    g.put(&s.tmux, "E1").unwrap();
    assert_eq!(local(&s, "E1", "key-table"), None);
    assert_eq!(local(&s, "E1", "@pitwall_back").as_deref(), Some("return"));
    let f12 = s.tmux.run(&["list-keys", "-T", "root", "F12"]).unwrap();
    assert!(f12.contains("switch-client -l"), "{f12}");
}

#[test]
fn the_poll_takes_off_only_old_guides_with_no_client() {
    let Some(s) = server() else { return };
    let g = Guide::new(&s.tmux, true, Selection::MONO).unwrap();
    g.put(&s.tmux, "E1").unwrap();
    // Just put up: its client may still be on the way.
    assert!(guide::take_stale(&s.tmux, 60).unwrap().is_empty());
    assert_eq!(guide::take_stale(&s.tmux, 0).unwrap(), ["E1"]);
    assert_eq!(local(&s, "E1", "@pitwall_guide"), None);
    assert_eq!(local(&s, "E1", "@pitwall_back"), None);
    assert!(guide::take_stale(&s.tmux, 0).unwrap().is_empty());
}

/// A panel killed with SIGKILL while attached restores nothing and leaves its guide on the
/// session. The next panel's first poll takes it off once its grace is over, so an agent is
/// never left guided. This runs the real `pitwall` binary as the next panel.
#[test]
fn the_next_panel_cleans_up_after_one_that_was_killed() {
    let Some(s) = server() else { return };
    s.tmux.set_session_option("E1", "status", "off").unwrap();
    let g = Guide::new(&s.tmux, false, Selection::MONO).unwrap();
    g.put(&s.tmux, "E1").unwrap();
    // As old as a guide left by a panel killed a while ago: past the grace.
    let json = s
        .tmux
        .session_option("E1", "@pitwall_guide")
        .unwrap()
        .unwrap();
    let mut saved: serde_json::Value = serde_json::from_str(&json).unwrap();
    saved["at"] = 0.into();
    s.tmux
        .set_session_option("E1", "@pitwall_guide", &saved.to_string())
        .unwrap();
    assert_eq!(local(&s, "E1", "@pitwall_back").as_deref(), Some("detach"));

    // The next panel.
    write_config(&s.home);
    let mut panel: Vec<String> = ["new-session", "-d", "-x", "100", "-y", "30", "-s", "panel"]
        .map(String::from)
        .into();
    panel.extend(
        s.home
            .pitwall_argv(common::BIN, &[], &["PITWALL_CLAUDE_CMD=sleep 600"]),
    );
    s.tmux.run(&panel).unwrap();

    let restored = (0..50).any(|_| {
        std::thread::sleep(std::time::Duration::from_millis(100));
        local(&s, "E1", "@pitwall_guide").is_none()
    });
    assert!(
        restored,
        "the panel did not take the guide off E1 within 5 s"
    );
    assert_eq!(local(&s, "E1", "key-table"), None);
    assert_eq!(local(&s, "E1", "status-format"), None);
    assert_eq!(local(&s, "E1", "status").as_deref(), Some("off"));
}

fn wait_for(what: &str, mut ok: impl FnMut() -> bool) {
    for _ in 0..60 {
        if ok() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    panic!("timed out waiting for {what}");
}

/// A tmux server of the test's own, beside the workspace's in the temp home.
fn host(home: &common::Home) -> NamedServer {
    NamedServer(Tmux::new(&home.path().join("host").to_string_lossy()).unwrap())
}

struct NamedServer(Tmux);

impl Drop for NamedServer {
    #[expect(
        clippy::let_underscore_must_use,
        reason = "best-effort cleanup: the server may already be gone"
    )]
    fn drop(&mut self) {
        let _ = self.0.run(&["kill-server"]);
    }
}

#[test]
fn ag_attach_outside_tmux_keeps_root_prefix_and_f12_returns() {
    if Command::new("tmux").arg("-V").output().is_err() {
        eprintln!("skipped: tmux is not installed");
        return;
    }
    let home = common::Home::new();
    let agents = NamedServer(home.tmux());
    let host = host(&home);
    // Keep the host server alive between ephemeral attach sessions (h1/h2/h3).
    host.0
        .run(&["new-session", "-d", "-s", "keepalive", "sleep 600"])
        .unwrap();

    agents
        .0
        .run(&["new-session", "-d", "-s", "E1", "sleep 600"])
        .unwrap();
    agents
        .0
        .run(&["new-session", "-d", "-s", "E2", "cat -v"])
        .unwrap();

    write_config(&home);
    home.share_env(&agents.0);

    let run_attach = |session: &str| {
        let mut argv: Vec<String> = ["new-session", "-d", "-s", session]
            .map(String::from)
            .into();
        argv.extend(home.pitwall_argv(common::BIN, &["TMUX"], &[]));
        argv.extend(["attach".into(), "E1".into()]);
        host.0.run(&argv).unwrap();
    };
    let clients = || {
        agents
            .0
            .run(&["list-clients", "-F", "#{session_name}\t#{client_key_table}"])
            .unwrap_or_default()
    };

    // 1. Attach via `pitwall attach E1`: key-table stays `root` and F12 detaches.
    run_attach("h1");
    wait_for("client attached to E1", || clients().contains("E1\t"));
    assert_eq!(
        clients().trim(),
        "E1\troot",
        "session must keep root key-table so tmux prefix stays native"
    );
    host.0.run(&["send-keys", "-t", "=h1:", "F12"]).unwrap();
    wait_for("F12 to detach client from E1", || {
        clients().trim().is_empty()
    });

    // 2. Re-attach and verify tmux prefix (Ctrl-B d) still detaches.
    run_attach("h2");
    wait_for("second client attached to E1", || {
        clients().contains("E1\t")
    });
    host.0.run(&["send-keys", "-t", "=h2:", "C-b"]).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(100));
    host.0.run(&["send-keys", "-t", "=h2:", "d"]).unwrap();
    wait_for("Ctrl-B d to detach client from E1", || {
        clients().trim().is_empty()
    });

    // 3. On an unguided session (E2), F12 must not detach.
    let mut attach_e2 = vec![
        "new-session".into(),
        "-d".into(),
        "-s".into(),
        "h3".into(),
        "env".into(),
        "-u".into(),
        "TMUX".into(),
    ];
    attach_e2.extend(agents.0.prefix());
    attach_e2.extend(["attach-session".into(), "-t".into(), "=E2".into()]);
    host.0.run(&attach_e2).unwrap();
    wait_for("client attached to E2", || clients().contains("E2\t"));
    host.0.run(&["send-keys", "-t", "=h3:", "F12"]).unwrap();
    wait_for("F12 to pass through to unguided E2 pane", || {
        agents
            .0
            .capture("E2", 10)
            .unwrap_or_default()
            .contains("^[[24~")
    });
    assert_eq!(
        clients().trim(),
        "E2\troot",
        "F12 on an unguided session must not detach"
    );
}

#[test]
fn ag_attach_inside_tmux_keeps_root_prefix_and_f12_returns() {
    if Command::new("tmux").arg("-V").output().is_err() {
        eprintln!("skipped: tmux is not installed");
        return;
    }
    let home = common::Home::new();
    let agents = NamedServer(home.tmux());
    let host = host(&home);

    agents
        .0
        .run(&["new-session", "-d", "-s", "E1", "sleep 600"])
        .unwrap();
    agents
        .0
        .run(&["new-session", "-d", "-s", "panel", "sh"])
        .unwrap();

    write_config(&home);
    home.share_env(&agents.0);

    // Attach a client to `panel` inside the host tmux.
    let mut attach_panel = vec![
        "new-session".into(),
        "-d".into(),
        "-s".into(),
        "host".into(),
        "env".into(),
        "-u".into(),
        "TMUX".into(),
    ];
    attach_panel.extend(agents.0.prefix());
    attach_panel.extend(["attach-session".into(), "-t".into(), "=panel".into()]);
    host.0.run(&attach_panel).unwrap();

    let clients = || {
        agents
            .0
            .run(&["list-clients", "-F", "#{session_name}\t#{client_key_table}"])
            .unwrap_or_default()
    };
    wait_for("client attached to panel", || clients().contains("panel\t"));

    let cmd = home.pitwall_line(&["attach", "E1"]);

    // 1. Inside tmux, `pitwall attach E1` switches client; key-table stays `root` and F12 returns.
    agents.0.type_line("panel", &cmd).unwrap();
    wait_for("client switched to E1", || clients().contains("E1\t"));
    assert_eq!(clients().trim(), "E1\troot");
    host.0.run(&["send-keys", "-t", "=host:", "F12"]).unwrap();
    wait_for("F12 to return to panel", || clients().contains("panel\t"));

    // 2. Re-enter E1 and verify Ctrl-B L also returns to panel.
    agents.0.type_line("panel", &cmd).unwrap();
    wait_for("client switched to E1 again", || clients().contains("E1\t"));
    host.0.run(&["send-keys", "-t", "=host:", "C-b"]).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(100));
    host.0.run(&["send-keys", "-t", "=host:", "L"]).unwrap();
    wait_for("Ctrl-B L to return to panel", || {
        clients().contains("panel\t")
    });
}

#[test]
fn ag_attach_from_different_tmux_server_attaches_instead_of_switch_client() {
    if Command::new("tmux").arg("-V").output().is_err() {
        eprintln!("skipped: tmux is not installed");
        return;
    }
    let home = common::Home::new();
    let agents = NamedServer(home.tmux());
    let host = host(&home);
    // Keep the host server alive between ephemeral attach sessions (h1/h2/h3).
    host.0
        .run(&["new-session", "-d", "-s", "keepalive", "sleep 600"])
        .unwrap();

    agents
        .0
        .run(&["new-session", "-d", "-s", "E1", "sleep 600"])
        .unwrap();
    write_config(&home);
    home.share_env(&agents.0);

    // Deliberately keep host's $TMUX set: it points at `host_sock`, not `agents_sock`.
    let mut argv: Vec<String> = ["new-session", "-d", "-s", "h1"].map(String::from).into();
    argv.extend(home.pitwall_argv(common::BIN, &[], &[]));
    argv.extend(["attach".into(), "E1".into()]);
    host.0.run(&argv).unwrap();

    let clients = || {
        agents
            .0
            .run(&["list-clients", "-F", "#{session_name}\t#{client_key_table}"])
            .unwrap_or_default()
    };
    wait_for("client attached to E1 from another tmux server", || {
        clients().contains("E1\t")
    });
    assert_eq!(
        clients().trim(),
        "E1\troot",
        "session must keep root key-table so tmux prefix stays native"
    );
    host.0.run(&["send-keys", "-t", "=h1:", "F12"]).unwrap();
    wait_for("F12 to detach client from E1", || {
        clients().trim().is_empty()
    });
}

#[test]
fn ag_open_split_inside_tmux_keeps_root_prefix_and_f12_returns() {
    if Command::new("tmux").arg("-V").output().is_err() {
        eprintln!("skipped: tmux is not installed");
        return;
    }
    let home = common::Home::new();
    let agents = NamedServer(home.tmux());
    let host = host(&home);
    host.0
        .run(&["new-session", "-d", "-s", "keepalive", "sleep 600"])
        .unwrap();

    for name in ["E1", "E2"] {
        agents
            .0
            .run(&["new-session", "-d", "-s", name, "sleep 600"])
            .unwrap();
    }
    agents
        .0
        .run(&["new-session", "-d", "-s", "panel", "sh"])
        .unwrap();

    write_config(&home);
    home.share_env(&agents.0);

    let mut attach_panel = vec![
        "new-session".into(),
        "-d".into(),
        "-s".into(),
        "host".into(),
        "env".into(),
        "-u".into(),
        "TMUX".into(),
    ];
    attach_panel.extend(agents.0.prefix());
    attach_panel.extend(["attach-session".into(), "-t".into(), "=panel".into()]);
    host.0.run(&attach_panel).unwrap();

    let outer_client = || {
        agents
            .0
            .run(&["list-clients", "-F", "#{session_name}\t#{client_key_table}"])
            .unwrap_or_default()
    };
    wait_for("client attached to panel", || {
        outer_client().contains("panel\t")
    });

    let cmd = home.pitwall_line(&["open", "E1", "E2", "--split"]);

    agents.0.type_line("panel", &cmd).unwrap();
    wait_for("client switched to pitwall-view", || {
        outer_client().contains("pitwall-view\t")
    });
    assert!(
        outer_client().contains("pitwall-view\troot"),
        "pitwall-view client must keep root key-table: {}",
        outer_client()
    );
    host.0.run(&["send-keys", "-t", "=host:", "F12"]).unwrap();
    wait_for("F12 to return from pitwall-view to panel", || {
        outer_client().contains("panel\t")
    });

    agents.0.type_line("panel", &cmd).unwrap();
    wait_for("client switched to pitwall-view again", || {
        outer_client().contains("pitwall-view\t")
    });
    host.0.run(&["send-keys", "-t", "=host:", "C-b"]).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(100));
    host.0.run(&["send-keys", "-t", "=host:", "L"]).unwrap();
    wait_for("Ctrl-B L to return from pitwall-view to panel", || {
        outer_client().contains("panel\t")
    });
}

/// What tmux is told to draw follows the guide's theme: the theme's colours, or under `mono`
/// (`NO_COLOR`) none at all.
#[test]
fn the_guide_draws_in_its_theme() {
    let Some(s) = server() else { return };
    let neon = Selection {
        name: pitwall::palette::ThemeName::NeonRain,
        palette: Some(NEON_RAIN),
    };
    for (name, theme) in [("E1", neon), ("E2", Selection::MONO)] {
        Guide::new(&s.tmux, false, theme)
            .unwrap()
            .put(&s.tmux, name)
            .unwrap();
    }
    let surface = NEON_RAIN.surface.to_string();
    let style = local(&s, "E1", "status-style").unwrap();
    assert!(style.contains(&surface), "{style}");
    let mono_style = local(&s, "E2", "status-style").unwrap();
    assert!(!mono_style.contains('#'), "{mono_style}");
    let mono_line = s
        .tmux
        .session_option("E2", "status-format[0]")
        .unwrap()
        .unwrap();
    assert!(!mono_line.contains("=#"), "{mono_line}");
}
