//! `pitwall workspace` through the real binary, with temp XDG folders and `TMUX_TMPDIR`, so
//! neither the user's config nor any of their tmux servers can be reached.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

struct Env {
    root: tempfile::TempDir,
    sockets: Vec<String>,
}

impl Env {
    fn new() -> Self {
        // Short on purpose: a unix socket path has about 100 bytes.
        let root = tempfile::Builder::new()
            .prefix("pw")
            .tempdir_in("/tmp")
            .unwrap();
        for dir in ["home", "config", "state", "tmux", "cwd"] {
            fs::create_dir(root.path().join(dir)).unwrap();
        }
        Self {
            root,
            sockets: Vec::new(),
        }
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.root.path().join(rel)
    }

    fn config(&self, name: &str) -> PathBuf {
        self.path(&format!("config/pitwall/workspaces/{name}.toml"))
    }

    fn state(&self, name: &str) -> PathBuf {
        self.path(&format!("state/pitwall/{name}"))
    }

    fn write(&self, rel: &str, text: &str) -> PathBuf {
        let path = self.path(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, text).unwrap();
        path
    }

    fn command(&self, program: &str) -> Command {
        let mut cmd = Command::new(program);
        cmd.env("HOME", self.path("home"))
            .env("XDG_CONFIG_HOME", self.path("config"))
            .env("XDG_STATE_HOME", self.path("state"))
            .env("TMUX_TMPDIR", self.path("tmux"))
            .current_dir(self.path("cwd"));
        for var in [
            "TMUX",
            "LANG",
            "LC_ALL",
            "LC_CTYPE",
            "CLAUDE_CONFIG_DIR",
            "PITWALL_CONFIG",
            "PITWALL_STATE_DIR",
            "PITWALL_TMUX",
            "AG_CONFIG",
            "AG_STATE_DIR",
        ] {
            cmd.env_remove(var);
        }
        cmd
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(env!("CARGO_BIN_EXE_pitwall"))
            .args(args)
            .output()
            .unwrap()
    }

    /// Stdout of a run that must succeed.
    fn ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(out.status.success(), "{args:?}: {}", stderr(&out));
        String::from_utf8(out.stdout).unwrap()
    }

    /// Stderr of a run that must fail.
    fn err(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(!out.status.success(), "{args:?} succeeded");
        stderr(&out)
    }

    /// A session on a private server, `false` where tmux is not installed.
    fn session(&mut self, socket: &str, name: &str) -> bool {
        if Command::new("tmux").arg("-V").output().is_err() {
            eprintln!("skipped: tmux is not installed");
            return false;
        }
        self.sockets.push(socket.to_owned());
        let out = self
            .command("tmux")
            .args(["-L", socket, "new-session", "-d", "-s", name, "sleep 600"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", stderr(&out));
        true
    }
}

impl Drop for Env {
    #[expect(
        clippy::let_underscore_must_use,
        reason = "best-effort cleanup: the server may already be gone"
    )]
    fn drop(&mut self) {
        for socket in &self.sockets {
            let _ = self
                .command("tmux")
                .args(["-L", socket, "kill-server"])
                .output();
        }
    }
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap()
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

fn has(text: &str, needles: &[&str]) {
    for n in needles {
        assert!(text.contains(n), "{text:?} lacks {n:?}");
    }
}

/// A config from before workspaces, with `socket` as its `[tmux]` line, if any.
fn legacy(socket: Option<&str>) -> String {
    let tmux = socket.map_or(String::new(), |s| format!("[tmux]\nsocket = \"{s}\"\n\n"));
    format!(
        "{tmux}[kind.claude]\nprefix = \"E\"\ndir = \"~/work/acme\"\nconfig_dir = \"~/.claude\"\n\
         command = \"claude -n {{name}}\"\nbusy_mark = \"esc to interrupt\"\n"
    )
}

#[test]
fn new_writes_the_builtin_and_refuses_an_existing_or_bad_name() {
    let env = Env::new();
    let out = env.ok(&["workspace", "new", "acme"]);
    has(&out, &["created workspace acme", "pitwall-acme"]);
    let text = read(&env.config("acme"));
    has(&text, &[env.path("home").to_str().unwrap()]);
    assert!(!text.contains('~') && !text.contains("socket"), "{text}");
    assert!(env.state("acme").is_dir());

    has(&env.err(&["workspace", "new", "acme"]), &["already exists"]);
    assert_eq!(read(&env.config("acme")), text);
    has(&env.err(&["workspace", "new", "Acme"]), &["invalid"]);
}

#[test]
fn the_command_the_migration_error_gives_works_with_the_old_variables_set() {
    for socket in [Some(""), None] {
        let env = Env::new();
        let from = env.write("old/config.toml", &legacy(socket));
        env.write("old/state/labels.json", "{\"E1\": \"alpha\"}\n");
        env.write("old/state/events.jsonl", "");
        let old_state = env.path("old/state");
        let run = |args: &[&str]| {
            env.command(env!("CARGO_BIN_EXE_pitwall"))
                .args(args)
                .env("AG_CONFIG", &from)
                .env("AG_STATE_DIR", &old_state)
                .output()
                .unwrap()
        };
        has(&stderr(&run(&["status"])), &["workspace new <name> --from"]);

        let out = run(&[
            "workspace",
            "new",
            "acme",
            "--from",
            from.to_str().unwrap(),
            "--state-from",
            old_state.to_str().unwrap(),
        ]);
        assert!(out.status.success(), "{}", stderr(&out));
        has(
            &stderr(&out),
            &["default tmux server", "pitwall-acme", "tmux attach"],
        );

        let text = read(&env.config("acme"));
        assert!(!text.contains("socket") && !text.contains('~'), "{text}");
        has(&text, &[env.path("home/work/acme").to_str().unwrap()]);
        assert!(!text.contains("prices"), "defaults are not frozen: {text}");
        assert_eq!(
            read(&env.state("acme").join("labels.json")),
            "{\"E1\": \"alpha\"}\n"
        );
        assert!(env.state("acme").join("events.jsonl").exists());
        assert!(
            old_state.join("labels.json").exists(),
            "copied, never moved"
        );
    }
}

#[test]
fn new_keeps_a_legacy_socket_and_socket_overrides_it() {
    let env = Env::new();
    let from = env.write("old.toml", &legacy(Some("mgr-a")));
    let from = from.to_str().unwrap();
    let out = env.run(&["workspace", "new", "a", "--from", from]);
    assert!(out.status.success(), "{}", stderr(&out));
    has(&stderr(&out), &["kept the legacy tmux socket mgr-a"]);
    has(&read(&env.config("a")), &["socket = \"mgr-a\""]);

    env.ok(&["workspace", "new", "b", "--from", from, "--socket", "mgr-b"]);
    has(&read(&env.config("b")), &["socket = \"mgr-b\""]);
}

/// A config from before `repo_settings`, its antigravity folder `dir`, plus `extra` lines.
fn agy_config(dir: &Path, extra: &str) -> String {
    format!(
        "[kind.antigravity]\nprefix = \"G\"\ndir = \"{}\"\n{extra}",
        dir.display()
    )
}

#[test]
fn new_says_when_the_repository_settings_are_no_longer_passed() {
    let env = Env::new();
    let dir = env.path("work/acme");
    env.write("work/acme/.agents/settings.json", "{}");
    let from = |text: &str| env.write("old.toml", text);
    let note = "repo_settings";

    let old = agy_config(&dir, "");
    let out = env.run(&[
        "workspace",
        "new",
        "a",
        "--from",
        from(&old).to_str().unwrap(),
    ]);
    assert!(out.status.success(), "{}", stderr(&out));
    has(
        &stderr(&out),
        &[
            note,
            ".agents/settings.json",
            "opt-in",
            "repo_settings = true",
        ],
    );
    let copy = read(&env.config("a"));
    assert!(!copy.contains(note), "the copy was changed: {copy}");

    // Chosen either way, there is nothing to say; so it is when there is no file or no table.
    let mut quiet = vec![
        agy_config(&dir, "repo_settings = true\n"),
        agy_config(&dir, "repo_settings = false\n"),
        agy_config(&env.path("work/other"), ""),
        legacy(None),
    ];
    quiet.push(format!(
        "{}\n{}",
        legacy(None),
        agy_config(&env.path("work/none"), "")
    ));
    for (i, text) in quiet.iter().enumerate() {
        let name = format!("q{i}");
        let out = env.run(&[
            "workspace",
            "new",
            &name,
            "--from",
            from(text).to_str().unwrap(),
        ]);
        assert!(out.status.success(), "{}", stderr(&out));
        assert!(!stderr(&out).contains(note), "{text}: {}", stderr(&out));
    }
    // And a new workspace without --from never mentions it.
    let out = env.run(&["workspace", "new", "plain"]);
    assert!(!stderr(&out).contains(note), "{}", stderr(&out));
}

#[test]
fn new_refusals_leave_nothing_behind() {
    let env = Env::new();
    env.ok(&["workspace", "new", "a"]);
    let nothing = |name: &str| {
        assert!(!env.config(name).exists(), "{name}: config");
        assert!(!env.state(name).exists(), "{name}: state");
    };

    // Both use the prefix E: sharing it is fine, sharing a server is not.
    let e = env.err(&["workspace", "new", "c", "--socket", "pitwall-a"]);
    has(&e, &["a.toml", "c.toml", "share the tmux socket", "prefix"]);
    nothing("c");

    // The same server spelled as the path tmux puts it at.
    let path = env.path("tmux/tmux-501/pitwall-a"); // any uid: tmux-*;
    let e = env.err(&["workspace", "new", "c", "--socket", path.to_str().unwrap()]);
    has(&e, &["share the tmux socket"]);
    nothing("c");

    has(
        &env.err(&["workspace", "new", "c", "--socket", ""]),
        &["default tmux server"],
    );
    let missing = env.path("nope.toml");
    let e = env.err(&["workspace", "new", "c", "--from", missing.to_str().unwrap()]);
    has(&e, &["nope.toml", "leave --from out"]);
    let bad = env.write("bad.toml", "[kind.claude]\nprefix = \"e\"\n");
    let e = env.err(&["workspace", "new", "c", "--from", bad.to_str().unwrap()]);
    has(&e, &["bad.toml"]);
    let file = env.write("file", "");
    let e = env.err(&[
        "workspace",
        "new",
        "c",
        "--state-from",
        file.to_str().unwrap(),
    ]);
    has(&e, &["not a folder"]);
    nothing("c");
}

#[test]
fn state_from_never_overwrites_and_a_missing_folder_is_said() {
    let env = Env::new();
    env.write("old/labels.json", "{}");
    env.write("state/pitwall/a/labels.json", "{\"E1\": \"kept\"}");
    let old = env.path("old");
    let e = env.err(&[
        "workspace",
        "new",
        "a",
        "--state-from",
        old.to_str().unwrap(),
    ]);
    has(&e, &["already exists", "labels.json"]);
    assert_eq!(
        read(&env.state("a").join("labels.json")),
        "{\"E1\": \"kept\"}"
    );

    let missing = env.path("gone");
    let out = env.run(&[
        "workspace",
        "new",
        "b",
        "--state-from",
        missing.to_str().unwrap(),
    ]);
    assert!(out.status.success(), "{}", stderr(&out));
    has(&stderr(&out), &["does not exist"]);
}

#[test]
fn list_shows_each_workspace_its_agents_and_the_picked_one() {
    let mut env = Env::new();
    has(&env.ok(&["workspace", "list"]), &["no workspace yet"]);
    assert!(
        !env.config("default").exists(),
        "listing makes no workspace"
    );

    env.ok(&["workspace", "new", "a"]);
    env.ok(&["workspace", "new", "b", "--socket", "old-b"]);
    let running = env.session("pitwall-a", "E1") && env.session("pitwall-a", "notes");

    let out = env.run(&["workspace", "list"]);
    assert!(out.status.success(), "{}", stderr(&out));
    has(&stderr(&out), &["no workspace picked"]);
    has(
        &String::from_utf8_lossy(&out.stdout),
        &["pitwall-a", "old-b (override)"],
    );

    env.ok(&["workspace", "use", "a"]);
    let json: serde_json::Value =
        serde_json::from_str(&env.ok(&["workspace", "list", "--json"])).unwrap();
    let [a, b] = &json["workspaces"].as_array().unwrap()[..] else {
        panic!("{json}");
    };
    assert_eq!((&a["name"], &a["picked"]), (&"a".into(), &"marker".into()));
    assert_eq!(a["socket_override"], false);
    assert_eq!(a["state_dir"], env.state("a").to_str().unwrap());
    assert_eq!((&b["socket"], &b["picked"]), (&"old-b".into(), &().into()));
    assert_eq!(b["socket_override"], true);
    if running {
        assert_eq!(a["agents"], serde_json::json!(["E1"]));
        assert_eq!(b["agents"], serde_json::json!([]));
    }

    let out = env.ok(&["-w", "b", "workspace", "list"]);
    let line = out.lines().find(|l| l.starts_with('*')).unwrap();
    has(line, &["b", "--workspace"]);
}

#[test]
fn list_and_show_refuse_a_shared_socket_and_warn_on_shared_antigravity() {
    let env = Env::new();
    let dir = env.path("home");
    let config = format!(
        "[kind.antigravity]\nprefix = \"G\"\ndir = \"{}\"\n",
        dir.display()
    );
    let from = env.write("g.toml", &config);
    let from = from.to_str().unwrap();
    env.ok(&["workspace", "new", "a", "--from", from]);
    let out = env.run(&["workspace", "new", "b", "--from", from]);
    assert!(out.status.success());
    has(&stderr(&out), &["warning", "antigravity", "a and b"]);
    let out = env.run(&["workspace", "list"]);
    has(&stderr(&out), &["warning", "antigravity"]);

    // A hand edit that `new` never saw.
    let b = env.config("b");
    fs::write(
        &b,
        format!("[tmux]\nsocket = \"pitwall-a\"\n\n{}", read(&b)),
    )
    .unwrap();
    for args in [&["workspace", "list"][..], &["workspace", "show", "a"]] {
        has(&env.err(args), &["a.toml", "b.toml", "pitwall-a"]);
    }
}

#[test]
fn show_and_config_are_the_same_command() {
    let env = Env::new();
    env.ok(&["workspace", "new", "a"]);
    env.ok(&["workspace", "new", "b"]);
    let show = env.ok(&["workspace", "show", "a"]);
    has(
        &show,
        &[
            "# workspace a (--workspace)",
            "# tmux socket pitwall-a",
            env.config("a").to_str().unwrap(),
            env.state("a").to_str().unwrap(),
            "prefix = \"E\"",
        ],
    );
    assert_eq!(env.ok(&["-w", "a", "config"]), show);
    assert_eq!(env.ok(&["-w", "a", "workspace", "show"]), show);

    has(&env.err(&["workspace", "show"]), &["2 workspaces"]);
    has(&env.err(&["workspace", "show", "zz"]), &["does not exist"]);
    has(
        &env.err(&["-w", "a", "workspace", "show", "b"]),
        &["two workspaces"],
    );
}

#[test]
fn use_writes_a_marker_and_refuses_an_unknown_name() {
    let env = Env::new();
    env.ok(&["workspace", "new", "a"]);
    env.ok(&["workspace", "new", "b"]);
    env.ok(&["workspace", "use", "a"]);
    assert_eq!(read(&env.path("cwd/.pitwall")), "workspace = \"a\"\n");
    has(&env.ok(&["config"]), &["# workspace a (marker"]);

    let other = env.path("home");
    env.ok(&["workspace", "use", "b", other.to_str().unwrap()]);
    assert_eq!(read(&other.join(".pitwall")), "workspace = \"b\"\n");

    has(
        &env.err(&["workspace", "use", "zz"]),
        &["does not exist", "a, b"],
    );
    assert_eq!(read(&env.path("cwd/.pitwall")), "workspace = \"a\"\n");
    let missing = env.path("nope");
    let e = env.err(&["workspace", "use", "a", missing.to_str().unwrap()]);
    has(&e, &["not a folder"]);
}

#[test]
fn rm_refuses_while_sessions_run_and_keeps_state_unless_purged() {
    let mut env = Env::new();
    env.ok(&["workspace", "new", "a"]);
    env.ok(&["workspace", "new", "b"]);
    fs::write(env.state("a").join("labels.json"), "{}").unwrap();
    has(&env.err(&["workspace", "rm", "zz"]), &["does not exist"]);

    if env.session("pitwall-b", "E1") {
        let e = env.err(&["workspace", "rm", "b", "--purge"]);
        has(&e, &["still has tmux sessions", "E1", "kill-server"]);
        assert!(env.config("b").exists() && env.state("b").exists());
    }

    has(&env.ok(&["workspace", "rm", "a"]), &["stay in"]);
    assert!(!env.config("a").exists());
    assert!(env.state("a").join("labels.json").exists());

    env.ok(&["workspace", "new", "c"]);
    env.ok(&["workspace", "rm", "c", "--purge"]);
    assert!(!env.config("c").exists() && !env.state("c").exists());
}

#[test]
fn new_creates_the_config_and_state_for_the_user_alone() {
    let env = Env::new();
    env.ok(&["workspace", "new", "a"]);
    assert_eq!(mode(&env.config("a")), 0o600);
    assert_eq!(mode(&env.state("a")), 0o700);

    // Copies of files others can read, into a state folder left open by an earlier version.
    for name in ["labels.json", "events.jsonl"] {
        let from = env.write(&format!("old/{name}"), "");
        fs::set_permissions(from, fs::Permissions::from_mode(0o644)).unwrap();
    }
    fs::create_dir_all(env.state("b")).unwrap();
    fs::set_permissions(env.state("b"), fs::Permissions::from_mode(0o755)).unwrap();
    let old = env.path("old");
    env.ok(&[
        "workspace",
        "new",
        "b",
        "--state-from",
        old.to_str().unwrap(),
    ]);
    assert_eq!(mode(&env.config("b")), 0o600);
    assert_eq!(mode(&env.state("b")), 0o700);
    for name in ["labels.json", "events.jsonl"] {
        assert_eq!(mode(&env.state("b").join(name)), 0o600, "{name}");
    }
}

#[test]
fn show_masks_env_values_and_keeps_their_names() {
    let env = Env::new();
    let dir = env.path("home");
    let dir = dir.display();
    let config = format!(
        "[kind.claude]\nprefix = \"E\"\ndir = \"{dir}\"\nconfig_dir = \"{dir}\"\n\
         command = \"claude -n {{name}}\"\nbusy_mark = \"busy\"\n\
         env = {{ ACME_TOKEN = \"claude-value\" }}\n\n\
         [kind.antigravity]\nprefix = \"G\"\ndir = \"{dir}\"\n\
         env = {{ OTHER_KEY = \"antigravity-value\" }}\n"
    );
    let from = env.write("e.toml", &config);
    env.ok(&["workspace", "new", "a", "--from", from.to_str().unwrap()]);
    for args in [&["workspace", "show", "a"][..], &["-w", "a", "config"]] {
        let show = env.ok(args);
        has(&show, &["ACME_TOKEN = \"***\"", "OTHER_KEY = \"***\""]);
        assert!(!show.contains("-value"), "{show}");
    }
    // Only what is shown is masked.
    has(
        &read(&env.config("a")),
        &["claude-value", "antigravity-value"],
    );
}

/// A config that offers `kind`, with `hunter2` in an `env` and in a `secret_env` command of each
/// of its tables.
fn config_with_a_secret(kind: &str) -> &'static str {
    match kind {
        "claude" => {
            "[kind.claude]\nprefix = \"E\"\ndir = \"/w\"\nconfig_dir = \"/w\"\n\
             command = \"claude -n {name}\"\nbusy_mark = \"busy\"\nenv = { TOKEN = \"hunter2\" }\n\
             secret_env = { API_KEY = [\"pass\", \"show\", \"hunter2\"] }\n"
        }
        "antigravity" => {
            "[kind.antigravity]\nprefix = \"G\"\ndir = \"/w\"\nenv = { TOKEN = \"hunter2\" }\n\
             secret_env = { API_KEY = [\"pass\", \"show\", \"hunter2\"] }\n"
        }
        "codex" => {
            "[kind.codex]\nprefix = \"C\"\ndir = \"/w\"\nenv = { TOKEN = \"hunter2\" }\n\
             secret_env = { API_KEY = [\"pass\", \"show\", \"hunter2\"] }\n"
        }
        "generic" => {
            "[kind.generic.repl]\nprefix = \"R\"\ndir = \"/w\"\ncommand = \"repl\"\n\
             env = { TOKEN = \"hunter2\" }\n\
             secret_env = { API_KEY = [\"pass\", \"show\", \"hunter2\"] }\n"
        }
        "opencode" => {
            "[kind.opencode]\nprefix = \"O\"\ndir = \"/w\"\nenv = { TOKEN = \"hunter2\" }\n\
             secret_env = { API_KEY = [\"pass\", \"show\", \"hunter2\"] }\n"
        }
        other => {
            panic!("give {other} a config here, so its env and secret_env are known to be masked")
        }
    }
}

#[test]
fn show_masks_the_env_and_the_key_commands_of_every_kind() {
    let env = Env::new();
    for kind in pitwall::kinds::KINDS {
        let name = kind.name;
        let config = config_with_a_secret(name);
        env.write(&format!("config/pitwall/workspaces/{name}.toml"), config);
        for args in [&["workspace", "show", name][..], &["-w", name, "config"]] {
            let show = env.ok(args);
            let program = "API_KEY = [\n    \"pass\",\n    \"***\",\n    \"***\",\n]";
            has(
                &show,
                &[&format!("[kind.{name}"), "TOKEN = \"***\"", program],
            );
            assert!(!show.contains("hunter2"), "{name}: {show}");
        }
    }
}

#[test]
fn the_first_workspace_is_private_from_the_start_under_any_umask() {
    let env = Env::new();
    let out = env
        .command("sh")
        .args(["-c", "umask 000 && exec \"$0\" config"])
        .arg(env!("CARGO_BIN_EXE_pitwall"))
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    let config = env.config("default");
    assert_eq!(mode(&config), 0o600);
    assert_eq!(mode(config.parent().unwrap()), 0o700);
    assert_eq!(mode(&env.state("default")), 0o700);
}

#[test]
fn a_from_config_with_a_syntax_error_never_prints_the_value() {
    let env = Env::new();
    let from = env.path("cwd/broken.toml");
    fs::write(&from, "[kind.claude.env]\nSECRET_TOKEN = \"abc123\n").unwrap();
    let out = env.run(&["workspace", "new", "w", "--from", from.to_str().unwrap()]);
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!err.contains("abc123"), "{err}");
    assert!(err.contains("line 2"), "{err}");
}

#[test]
fn a_config_with_the_removed_trusted_bots_key_says_so() {
    let env = Env::new();
    let github = "[github]\nclone = \"~/work/acme\"\ntrusted_bots = [\"acme-bot[bot]\"]\n";
    env.write(
        "config/pitwall/workspaces/acme.toml",
        &(legacy(None) + github),
    );
    let err = env.err(&["-w", "acme", "config"]);
    has(
        &err,
        &["github.trusted_bots was removed: bots are never trusted"],
    );
    assert!(!err.contains("acme-bot"), "{err}");
}
