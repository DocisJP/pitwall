//! `pitwall graph` through the real binary (`docs/design/code-graph.md`), in a git repository, with
//! the stand-in engine `tests/fixtures/bin/codegraph`. No test writes a workspace config or starts
//! tmux: the command needs neither.

mod common;

use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use common::Home;

const NONE: &str = r#"{"initialized": false, "version": "1.6.7"}"#;
const LIMITS: &str = "\nA graph misses calls through function pointers, reflection, some macros, \
                      HTTP, queues and SQL. Check with grep before you call code unused.\n";
const QUIET: &str = "[1 0 1 unset]";

fn index(state: &str, outdated: bool, modified: u32) -> String {
    format!(
        r#"{{"initialized": true, "version": "1.6.7", "fileCount": 3,
            "pendingChanges": {{"added": 0, "modified": {modified}, "removed": 0}},
            "index": {{"state": "{state}", "reindexRecommended": {outdated}}}}}"#
    )
}

fn node(name: &str, file: &str, line: u32, lines: &str) -> String {
    format!(
        r#"{{"id": "{file}:{line}", "name": "{name}", "kind": "function", "filePath": "{file}",
            "startLine": {line}, "lines": [{lines}]}}"#
    )
}

/// A repository with `src/a.rs`, and a stand-in engine that has no index of it yet.
struct Fixture {
    home: Home,
    repo: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let home = Home::new();
        let repo = home.path().join("acme");
        fs::create_dir_all(repo.join("src")).unwrap();
        fs::create_dir(home.path().join("fake")).unwrap();
        fs::write(repo.join("src/a.rs"), "fn poll() {}\n").unwrap();
        let f = Self { home, repo };
        f.git(&["init", "-q"]);
        f.git(&["add", "src/a.rs"]);
        f.fake("status.out", NONE);
        f.fake("whole", &index("complete", false, 0));
        f
    }

    fn git(&self, args: &[&str]) -> String {
        let out = Command::new("git")
            .current_dir(&self.repo)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}");
        String::from_utf8(out.stdout).unwrap()
    }

    fn fake(&self, file: &str, text: &str) {
        fs::write(self.home.path().join("fake").join(file), text).unwrap();
    }

    /// What the engine was asked, `status` aside.
    fn calls(&self) -> String {
        fs::read_to_string(self.home.path().join("fake/calls")).unwrap_or_default()
    }

    fn command(&self, args: &[&str]) -> Command {
        let engine = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/bin/codegraph");
        let mut cmd = self.home.pitwall(&["graph"]);
        cmd.args(args)
            .current_dir(&self.repo)
            .env("PITWALL_CODEGRAPH", engine)
            .env("FAKE_GRAPH", self.home.path().join("fake"))
            // A user who turned these on, or moved the index, for the engine's own use.
            .env("DO_NOT_TRACK", "0")
            .env("CODEGRAPH_TELEMETRY", "1")
            .env("CODEGRAPH_DIR", ".elsewhere");
        cmd
    }

    fn answers(&self, args: &[&str]) -> String {
        let out = self.command(args).output().unwrap();
        assert!(out.status.success(), "{}", stderr(&out));
        String::from_utf8(out.stdout).unwrap()
    }

    fn refuses(&self, args: &[&str]) -> String {
        let out = self.command(args).output().unwrap();
        assert!(!out.status.success());
        assert!(out.stdout.is_empty(), "an answer with an error: {out:?}");
        stderr(&out)
    }
}

fn stderr(out: &Output) -> String {
    String::from_utf8(out.stderr.clone()).unwrap()
}

#[test]
fn the_first_question_makes_the_index_and_the_next_ones_sync_it() {
    let f = Fixture::new();
    f.fake("explore.out", "poll is in src/a.rs\n");
    let answer = f.answers(&["ask", "where", "is poll"]);
    assert_eq!(answer, format!("poll is in src/a.rs\n{LIMITS}"));
    f.answers(&["ask", "--", "--yes"]);
    assert_eq!(
        f.calls(),
        format!(
            "init --yes --local-only {QUIET}\nexplore -- where is poll {QUIET}\n\
             sync --quiet {QUIET}\nexplore -- --yes {QUIET}\n"
        )
    );
    assert_eq!(f.git(&["status", "--porcelain", "--", ".codegraph"]), "");
}

#[test]
fn an_index_that_is_not_whole_is_rebuilt() {
    for status in [index("indexing", false, 0), index("complete", true, 0)] {
        let f = Fixture::new();
        f.fake("status.out", &status);
        f.fake("explore.out", "x");
        f.answers(&["ask", "x"]);
        assert!(f.calls().starts_with("index --quiet"), "{}", f.calls());
    }
    let f = Fixture::new();
    f.fake("status.fail", "database disk image is malformed");
    f.fake("explore.out", "x");
    f.answers(&["ask", "x"]);
    assert!(f.calls().starts_with("index --quiet"), "{}", f.calls());
}

#[test]
fn a_failed_sync_is_an_error_and_not_an_old_answer() {
    let f = Fixture::new();
    f.fake("status.out", &index("complete", false, 1));
    f.fake("sync.fail", "disk full");
    f.fake("explore.out", "old");
    let e = f.refuses(&["ask", "x"]);
    assert!(
        e.contains("not up to date") && e.contains("disk full"),
        "{e}"
    );
    assert!(!f.calls().contains("explore"), "{}", f.calls());
}

#[test]
fn callers_are_listed_under_each_definition() {
    let f = Fixture::new();
    f.fake(
        "callers.out",
        &format!(
            r#"{{"filteredOut": false, "definitions": [
                {{"definition": {}, "callers": [{}, {}], "total": 9, "truncated": true}},
                {{"definition": {}, "callers": [], "total": 0, "truncated": false}}]}}"#,
            node("poll", "src/a.rs", 1, ""),
            node("watch", "src/b.rs", 4, "7, 9"),
            node("evil\\u001b[2J\\nfake", "src/c.rs", 2, "3"),
            node("poll", "src/d.rs", 5, ""),
        ),
    );
    assert_eq!(
        f.answers(&["callers", "poll"]),
        format!(
            "src/a.rs:1 function poll\n  callers: 2\n  src/b.rs:7,9 function watch\n  \
             src/c.rs:3 function evil\u{fffd}[2J\u{fffd}fake\n  \
             … 9 in all: narrow it with `ask`\n\
             src/d.rs:5 function poll\n  no callers found\n{LIMITS}"
        )
    );
}

#[test]
fn impact_leaves_out_the_symbol_itself() {
    let f = Fixture::new();
    let poll = node("poll", "src/a.rs", 1, "");
    f.fake(
        "impact.out",
        &format!(
            r#"{{"filteredOut": false, "definitions": [
                {{"definition": {poll}, "affected": [{poll}, {}]}}]}}"#,
            node("watch", "src/b.rs", 4, ""),
        ),
    );
    assert_eq!(
        f.answers(&["impact", "poll"]),
        format!("src/a.rs:1 function poll\n  affected: 1\n  src/b.rs:4 function watch\n{LIMITS}")
    );
}

#[test]
fn an_unknown_symbol_or_definition_is_an_error() {
    let f = Fixture::new();
    f.fake("callers.out", "ℹ Symbol \"nope\" not found\n");
    let e = f.refuses(&["callers", "nope"]);
    assert!(e.contains("Symbol \"nope\" not found"), "{e}");

    let all = format!(
        r#"{{"filteredOut": true, "definitions": [{{"definition": {}, "callers": []}}]}}"#,
        node("poll", "src/a.rs", 1, "")
    );
    f.fake("callers.out", &all);
    let e = f.refuses(&["callers", "poll", "--file", "b.rs"]);
    assert!(e.contains("b.rs") && e.contains("src/a.rs"), "{e}");
    assert!(f.calls().contains("--file=b.rs -- poll"), "{}", f.calls());
}

#[test]
fn tests_takes_paths_from_the_current_folder_and_only_real_ones() {
    let f = Fixture::new();
    f.fake("affected.out", r#"{"affectedTests": ["tests/a.rs"]}"#);
    let out = f
        .command(&["tests", "a.rs"])
        .current_dir(f.repo.join("src"))
        .output()
        .unwrap();
    let answer = String::from_utf8(out.stdout).unwrap();
    assert_eq!(answer, format!("tests/a.rs\n{LIMITS}"));
    let asked = format!("affected --json -- src/a.rs {QUIET}\n");
    assert!(f.calls().ends_with(&asked), "{}", f.calls());

    assert!(f.refuses(&["tests", "src/nope.rs"]).contains("nope.rs"));
    let e = f.refuses(&["tests", "../fake/whole"]);
    assert!(e.contains("outside this worktree"), "{e}");
}

#[test]
fn an_index_the_repository_supplies_is_refused() {
    let f = Fixture::new();
    let elsewhere = f.home.path().join("elsewhere");
    fs::create_dir(&elsewhere).unwrap();
    symlink(&elsewhere, f.repo.join(".codegraph")).unwrap();
    for args in [&["ask", "x"][..], &["status"]] {
        assert!(f.refuses(args).contains("is not a folder"));
    }
    assert_eq!(fs::read_dir(&elsewhere).unwrap().count(), 0);

    let f = Fixture::new();
    fs::create_dir(f.repo.join(".CodeGraph")).unwrap();
    fs::write(f.repo.join(".CodeGraph/codegraph.db"), "made up").unwrap();
    f.git(&["add", "-f", ".CodeGraph"]);
    assert!(f.refuses(&["ask", "x"]).contains("git tracks .codegraph"));
    assert_eq!(f.calls(), "");
}

#[test]
fn two_questions_at_once_take_turns_on_the_index() {
    let f = Fixture::new();
    f.fake("explore.out", "x");
    let mut first = f.command(&["ask", "x"]).spawn().unwrap();
    let second = f.command(&["ask", "x"]).output().unwrap();
    assert!(first.wait().unwrap().success());
    assert!(second.status.success(), "{}", stderr(&second));
}

#[test]
fn status_reports_the_index_and_changes_nothing() {
    let f = Fixture::new();
    let engine_line = |s: &str| s.starts_with("engine: codegraph 1.6.7 (/");
    let s = f.answers(&["status"]);
    assert!(
        engine_line(&s) && s.ends_with("index: none yet: the first question makes it\n"),
        "{s}"
    );
    f.fake("status.out", &index("complete", false, 2));
    let s = f.answers(&["status"]);
    let changed = "index: 3 files, 2 changed since: the next question syncs them\n";
    assert!(s.ends_with(changed), "{s}");
    assert!(!f.repo.join(".codegraph").exists());
    assert_eq!(f.calls(), "");
}

#[test]
fn skill_prints_a_skill_file_anywhere_and_names_only_commands_that_exist() {
    let f = Fixture::new();
    let out = f
        .command(&["skill"])
        .current_dir(f.home.path())
        .env("PITWALL_CODEGRAPH", "/nonexistent/codegraph")
        .output()
        .unwrap();
    let skill = String::from_utf8(out.stdout).unwrap();
    assert!(
        skill.starts_with("---\nname: code-graph\ndescription: "),
        "{skill}"
    );
    let named: Vec<&str> = skill
        .lines()
        .filter_map(|l| l.strip_prefix("pitwall graph ")?.split(' ').next())
        .collect();
    assert_eq!(named, ["callers", "impact", "tests", "ask"]);
    for command in named {
        let help = f.command(&[command, "--help"]).output().unwrap();
        assert!(help.status.success(), "{command}: {}", stderr(&help));
    }
}

#[test]
fn without_the_engine_or_a_repository_it_says_what_is_missing() {
    let f = Fixture::new();
    let git = Command::new("sh")
        .args(["-c", "command -v git"])
        .output()
        .unwrap();
    let git = PathBuf::from(String::from_utf8(git.stdout).unwrap().trim());
    let bin = f.home.path().join("bin");
    fs::create_dir(&bin).unwrap();
    symlink(git, bin.join("git")).unwrap();
    let out = f
        .command(&["ask", "x"])
        .env_remove("PITWALL_CODEGRAPH")
        .env("PATH", &bin)
        .output()
        .unwrap();
    assert!(
        stderr(&out).contains("codegraph is not on PATH"),
        "{}",
        stderr(&out)
    );

    let out = f
        .command(&["ask", "x"])
        .current_dir(f.home.path())
        .output()
        .unwrap();
    assert!(
        stderr(&out).contains("works in a git worktree"),
        "{}",
        stderr(&out)
    );
}
