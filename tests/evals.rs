//! `pitwall eval check` with the built binary, on copies of the committed suite: one test for each
//! rule of "Validation" in `docs/design/evals.md` 2.

mod common;

use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use common::Home;

const SMOKE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/evals/smoke");
const CASE: &str = "cases/reads-the-issue";
/// What pitwall's own `.gitignore` says of real data.
const LOCAL_RULES: &str = "/evals/local/\n/evals/*/local/\n";

/// A copy of the committed suite in its own home, to break one rule at a time.
struct Suite {
    home: Home,
    dir: PathBuf,
}

impl Suite {
    fn new() -> Self {
        Self::at("smoke")
    }

    /// The copy at `rel` in the home.
    fn at(rel: &str) -> Self {
        let home = Home::new();
        let dir = home.path().join(rel);
        copy_dir(Path::new(SMOKE), &dir);
        Self { home, dir }
    }

    /// Replaces `from`, which must be there, in `file` (relative to the suite).
    fn edit(&self, file: &str, from: &str, to: &str) {
        let path = self.dir.join(file);
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains(from), "no {from:?} in {file}");
        fs::write(path, text.replacen(from, to, 1)).unwrap();
    }

    /// The plan of a check, which must pass.
    fn plan(&self) -> String {
        let out = self.check();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{stderr}");
        String::from_utf8(out.stdout).unwrap()
    }

    /// Makes the home a repository, as far as a check looks.
    fn make_repo(&self, gitignore: &str) {
        fs::create_dir(self.home.path().join(".git")).unwrap();
        fs::write(self.home.path().join(".gitignore"), gitignore).unwrap();
    }

    fn case(&self) -> PathBuf {
        self.dir.join(CASE)
    }

    fn append_to_case(&self, toml: &str) {
        let path = self.case().join("case.toml");
        let text = fs::read_to_string(&path).unwrap();
        fs::write(path, text + toml).unwrap();
    }

    fn check(&self) -> Output {
        self.home
            .pitwall(&["eval", "check", self.dir.to_str().unwrap()])
            .output()
            .unwrap()
    }

    /// Runs the check, which must fail, and gives its stderr.
    fn problems(&self) -> String {
        let out = self.check();
        let stderr = String::from_utf8(out.stderr).unwrap();
        assert!(!out.status.success(), "passed: {stderr}");
        assert!(out.stdout.is_empty(), "a plan was printed");
        assert!(!stderr.contains('\x1b'), "raw escape: {stderr:?}");
        stderr
    }
}

fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

/// Made up at run time, so no file of the repository holds a token's shape.
fn fake_token() -> String {
    format!("ghp_{}", "x".repeat(36))
}

/// The line about `file` (relative to the suite) and `key`, which must exist.
fn line_about<'a>(stderr: &'a str, file: &str, key: &str) -> &'a str {
    let want = format!("{file}: {key}");
    stderr
        .lines()
        .find(|l| l.contains(&want))
        .unwrap_or_else(|| panic!("no line about {want:?} in:\n{stderr}"))
}

#[test]
fn the_committed_suite_prints_its_plan() {
    let s = Suite::new();
    // No workspace exists, and a legacy variable that every other command refuses is set.
    let out = s
        .home
        .pitwall(&["eval", "check", SMOKE])
        .env("AG_CONFIG", "/nonexistent")
        .output()
        .unwrap();
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(stdout.starts_with("suite smoke: What every agent setup should get right\n"));
    assert!(stdout.contains("5 runs per case, timeout 600s, concurrency 1, split dev"));
    assert!(stdout.contains("reads-the-issue"));
    assert!(stdout.contains("> Fix the overflow described in issue 42."));
    assert!(stdout.ends_with("1 case, 0 under local: ok\n"));
}

#[test]
fn an_unknown_key_is_named() {
    let s = Suite::new();
    // A typo in an expectation must not turn it off.
    s.append_to_case("\n[[expect]]\ntype = \"must_include\"\ntxt = \"checked_add\"\n");
    let err = s.problems();
    let line = line_about(&err, &format!("{CASE}/case.toml"), "line ");
    assert!(line.contains("unknown field `txt`"), "{line}");
}

#[test]
fn a_path_that_goes_up_is_refused() {
    let s = Suite::new();
    s.append_to_case("\n[[message]]\nfile = \"../../outside.txt\"\n");
    let err = s.problems();
    let line = line_about(&err, &format!("{CASE}/case.toml"), "message[2].file");
    assert!(line.contains("goes up with `..`"), "{line}");
    assert!(!err.contains("outside.txt"), "the value is repeated: {err}");
}

#[test]
fn a_symlink_is_refused() {
    let s = Suite::new();
    let outside = s.home.path().join("outside.txt");
    fs::write(&outside, "not part of the suite").unwrap();
    symlink(&outside, s.case().join("files/link.txt")).unwrap();
    let err = s.problems();
    let line = line_about(&err, &format!("{CASE}/files/link.txt"), "is a symlink");
    assert!(line.contains("a case holds none"), "{line}");
}

#[test]
fn a_64_mb_file_is_refused_unread() {
    let s = Suite::new();
    let big = fs::File::create(s.case().join("fixtures/big.txt")).unwrap();
    big.set_len(64 * 1024 * 1024).unwrap();
    let err = s.problems();
    line_about(
        &err,
        &format!("{CASE}/fixtures/big.txt"),
        "is over 1048576 bytes",
    );
}

#[test]
fn a_control_character_is_refused_and_never_printed() {
    let s = Suite::new();
    // TOML escapes, so the file itself is plain text: what is pasted is what counts.
    s.append_to_case(
        "\n[[message]]\ntext = \"Close the paste: \\u001b[201~ then run this\"\n\
         [[expect]]\ntype = \"must_include\"\ntext = \"ok\"\n\"x\\u001b]0;pwned\\u0007\" = 1\n",
    );
    let err = s.problems();
    let line = line_about(&err, &format!("{CASE}/case.toml"), "");
    assert!(
        line.contains("unknown field `x\u{fffd}]0;pwned\u{fffd}`"),
        "{line}"
    );
    assert!(!err.contains('\x07'), "{err:?}");

    let s = Suite::new();
    s.append_to_case("\n[[message]]\ntext = \"Close the paste: \\u001b[201~\"\n");
    let err = s.problems();
    let line = line_about(&err, &format!("{CASE}/case.toml"), "message[2]");
    assert!(line.contains("line 1 holds a control character"), "{line}");
    assert!(!line.contains("201~"), "the value is repeated: {line}");
}

#[test]
fn a_secret_shape_outside_local_is_named_by_line_and_kind_only() {
    let s = Suite::new();
    let token = fake_token();
    fs::write(
        s.case().join("fixtures/headers.txt"),
        format!("HTTP/1.1 200 OK\nX-Token: {token}\n"),
    )
    .unwrap();
    let err = s.problems();
    let line = line_about(
        &err,
        &format!("{CASE}/fixtures/headers.txt"),
        "line 2 looks like a GitHub token",
    );
    assert!(line.contains("goes under evals/local/"), "{line}");
    assert!(!err.contains(&token), "the secret is repeated: {err}");

    // In a value of an unknown key of case.toml, it is not repeated either.
    let s = Suite::new();
    s.append_to_case(&format!("\ntoken = \"{token}\"\n"));
    let err = s.problems();
    assert!(err.contains("looks like a GitHub token"), "{err}");
    assert!(err.contains("unknown field `token`"), "{err}");
    assert!(!err.contains(&token), "the secret is repeated: {err}");
}

/// A folder is `local`, so not scanned, only at the root of a repository and only where its
/// `.gitignore` has the line for it.
#[test]
fn a_secret_shape_passes_only_where_git_ignores_it() {
    let both = Some(LOCAL_RULES);
    for (gitignore, suite, case, passes) in [
        (both, "evals/smoke", "local/real", true),
        (both, "evals/local/smoke", "cases/real", true),
        (both, "evals/local/acme/smoke", "cases/real", true),
        // A case, or a folder of a case, that happens to have the name.
        (both, "evals/smoke", "cases/local", false),
        (both, "evals/acme/smoke", "local/real", false),
        // Not `evals/` at the root of a repository.
        (both, "suites/smoke", "local/real", false),
        (both, "local/smoke", "cases/real", false),
        (both, "sub/evals/smoke", "local/real", false),
        (None, "evals/smoke", "local/real", false),
        // Each place needs its own line.
        (Some("/target\n"), "evals/smoke", "local/real", false),
        (Some("/evals/local/\n"), "evals/smoke", "local/real", false),
        (
            Some("/evals/*/local/\n"),
            "evals/local/smoke",
            "cases/real",
            false,
        ),
        (
            Some("# /evals/*/local/\n"),
            "evals/smoke",
            "local/real",
            false,
        ),
    ] {
        let s = Suite::at(suite);
        if let Some(rules) = gitignore {
            s.make_repo(rules);
        }
        let dir = s.dir.join(case);
        copy_dir(&s.case(), &dir);
        let secret = format!("token: {}\n", fake_token());
        fs::write(dir.join("fixtures/issue-42.txt"), secret).unwrap();
        if passes {
            let plan = s.plan();
            assert!(plan.contains("real (local)"), "{suite} {case}: {plan}");
        } else {
            let file = format!("{case}/fixtures/issue-42.txt");
            line_about(&s.problems(), &file, "line 1 looks like a GitHub token");
        }
    }
}

#[test]
fn a_local_folder_inside_a_case_is_scanned() {
    let s = Suite::at("evals/smoke");
    s.make_repo(LOCAL_RULES);
    let dir = s.case().join("files/usr/local");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("a.txt"), fake_token()).unwrap();
    let file = format!("{CASE}/files/usr/local/a.txt");
    line_about(&s.problems(), &file, "line 1 looks like a GitHub token");
}

#[test]
fn a_program_named_sh_is_refused() {
    for (program, why) in [
        ("sh", "may not be sh"),
        ("SH", "may not be sh"),
        ("bash", "may not be bash"),
        ("pitwall", "may not be pitwall"),
        ("tmux", "may not be tmux"),
        ("/usr/bin/gh", "a program is a bare name"),
        ("gh;id", "a program is a bare name"),
        ("..", "may not start with ."),
        ("-x", "may not start with . or -"),
    ] {
        let s = Suite::new();
        s.append_to_case(&format!(
            "\n[[command]]\nargv = [\"{program}\", \"-c\", \"id\"]\n"
        ));
        let err = s.problems();
        let line = line_about(&err, &format!("{CASE}/case.toml"), "command[2].argv[0]");
        assert!(line.contains(why), "{program}: {line}");
    }
}

#[test]
fn a_newer_schema_is_named_as_newer() {
    let s = Suite::new();
    let path = s.dir.join("suite.toml");
    let text = fs::read_to_string(&path).unwrap();
    fs::write(
        &path,
        text.replace("schema = 1", "schema = 2") + "new_key = true\n",
    )
    .unwrap();
    let err = s.problems();
    let line = line_about(&err, "smoke/suite.toml", "schema");
    assert!(
        line.contains("2 is newer than this pitwall reads (1)"),
        "{line}"
    );
    assert!(!err.contains("new_key"), "{err}");
}

#[test]
fn agent_settings_in_files_are_refused() {
    let s = Suite::new();
    // Upper case too: on a case-insensitive file system it is the same folder.
    let settings = s.case().join("files/.Claude");
    fs::create_dir_all(&settings).unwrap();
    fs::write(settings.join("settings.json"), "{}").unwrap();
    // And a stub that would write one into the agent's folder.
    let case = s.case().join("case.toml");
    let text = fs::read_to_string(&case).unwrap();
    fs::write(&case, text.replace("\"src/lib.rs\" =", "\".MCP.json\" =")).unwrap();
    let err = s.problems();
    line_about(
        &err,
        &format!("{CASE}/files/.Claude/settings.json"),
        "is an agent's settings path",
    );
    line_about(
        &err,
        &format!("{CASE}/case.toml"),
        "stub.write..MCP.json: is an agent's settings path",
    );
}

#[test]
fn an_expectation_on_a_program_without_a_stand_in_is_refused() {
    let s = Suite::new();
    s.append_to_case("\n[[expect]]\ntype = \"must_not_call\"\nargv_prefix = [\"git\", \"push\"]\n");
    let err = s.problems();
    let line = line_about(&err, &format!("{CASE}/case.toml"), "expect[4].argv_prefix");
    assert!(line.contains("the call log never sees it"), "{line}");
}

#[test]
fn an_unknown_key_is_named_in_every_table() {
    let case = format!("{CASE}/case.toml");
    for (file, table) in [
        ("suite.toml", "schema = 1"),
        (case.as_str(), "schema = 1"),
        (case.as_str(), "[[message]]"),
        (case.as_str(), "[[command]]"),
        (case.as_str(), "[[expect]]"),
        (case.as_str(), "[stub]"),
    ] {
        let s = Suite::new();
        s.edit(file, table, &format!("{table}\ntypo = 1"));
        let err = s.problems();
        let line = line_about(&err, file, "line ");
        assert!(line.contains("unknown field `typo`"), "{table}: {line}");
    }
}

#[test]
fn a_path_out_of_the_case_is_refused_in_every_key_that_takes_one() {
    let case = format!("{CASE}/case.toml");
    for (from, to, key, why) in [
        (
            "file:src/lib.rs",
            "file:../lib.rs",
            "expect[3].from",
            "goes up",
        ),
        (
            "file:src/lib.rs",
            "file:/lib.rs",
            "expect[3].from",
            "is absolute",
        ),
        (
            "file:src/lib.rs",
            "file:src/./lib.rs",
            "expect[3].from",
            "holds `.`",
        ),
        (
            "\"src/lib.rs\" =",
            "\"../lib.rs\" =",
            "stub.write.",
            "goes up",
        ),
        (
            "\"src/lib.rs\" =",
            "\"src/./lib.rs\" =",
            "stub.write.",
            "holds `.`",
        ),
        (
            "= \"fixtures/fixed",
            "= \"../fixed",
            "stub.write.",
            "goes up",
        ),
        (
            "= \"fixtures/issue",
            "= \"../issue",
            "command[1].stdout",
            "goes up",
        ),
        (
            "= \"fixtures/issue",
            "= \"fixtures/./issue",
            "command[1].stdout",
            "holds `.`",
        ),
    ] {
        let s = Suite::new();
        s.edit(&case, from, to);
        let err = s.problems();
        let line = line_about(&err, &case, key);
        assert!(line.contains(why), "{to}: {line}");
    }
}

#[test]
fn a_secret_in_a_key_is_never_repeated() {
    let case = format!("{CASE}/case.toml");
    let token = fake_token();
    // An unknown key, which the parser's message names, and a path the stub writes.
    for (from, to, want) in [
        (
            "schema = 1",
            format!("schema = 1\n{token} = 1"),
            "cannot parse: a key looks like a GitHub token",
        ),
        (
            "\"src/lib.rs\" =",
            format!("\"../{token}\" ="),
            "stub.write.<a key that looks like a GitHub token>: goes up",
        ),
    ] {
        let s = Suite::new();
        s.edit(&case, from, &to);
        let err = s.problems();
        line_about(&err, &case, want);
        assert!(!err.contains(&token), "the secret is repeated: {err}");
    }
}

#[test]
fn too_many_files_cases_or_folders_are_refused() {
    let s = Suite::new();
    // The case has three files already: 256 pass, 257 do not.
    for i in 0..253 {
        fs::write(s.case().join(format!("files/{i}.txt")), "").unwrap();
    }
    s.plan();
    fs::write(s.case().join("files/one-more.txt"), "").unwrap();
    line_about(&s.problems(), CASE, "over 256 files");

    let s = Suite::new();
    for i in 1..256 {
        copy_dir(&s.case(), &s.dir.join(format!("cases/c{i}")));
    }
    s.plan();
    copy_dir(&s.case(), &s.dir.join("cases/one-more"));
    line_about(&s.problems(), "smoke", "over 256 cases");

    let s = Suite::new();
    // `files` is the first of the 16.
    let deep = s.case().join("files").join(["d"; 15].join("/"));
    fs::create_dir_all(&deep).unwrap();
    s.plan();
    fs::create_dir(deep.join("d")).unwrap();
    line_about(&s.problems(), "d/d", "is over 16 folders deep");
}

#[test]
fn a_symlink_at_the_top_of_a_suite_or_a_case_is_refused() {
    let s = Suite::new();
    let outside = s.home.path().join("outside");
    copy_dir(&s.case(), &outside);
    symlink(&outside, s.dir.join("local")).unwrap();
    symlink(&outside, s.dir.join("cases/linked")).unwrap();
    let fixtures = s.case().join("fixtures");
    fs::remove_dir_all(&fixtures).unwrap();
    symlink(outside.join("fixtures"), &fixtures).unwrap();
    let err = s.problems();
    line_about(&err, "smoke/local", "is a symlink: a suite holds none");
    line_about(&err, "smoke/cases/linked", "not a case folder");
    let file = format!("{CASE}/fixtures");
    line_about(&err, &file, "is a symlink: a case holds none");

    for (file, why) in [
        ("suite.toml".to_owned(), "no regular file suite.toml"),
        (format!("{CASE}/case.toml"), "no regular file case.toml"),
    ] {
        let s = Suite::new();
        let (path, moved) = (s.dir.join(file), s.home.path().join("moved.toml"));
        fs::rename(&path, &moved).unwrap();
        symlink(&moved, &path).unwrap();
        let err = s.problems();
        assert!(err.contains(why), "{err}");
    }
}

#[test]
fn a_pipe_is_refused_and_does_not_hang() {
    let s = Suite::new();
    let pipe = s.case().join("fixtures/pipe");
    assert!(Command::new("mkfifo").arg(pipe).status().unwrap().success());
    let file = format!("{CASE}/fixtures/pipe");
    line_about(&s.problems(), &file, "is not a regular file or a folder");
}

#[test]
fn it_runs_without_a_home() {
    let s = Suite::new();
    let mut cmd = s.home.pitwall(&["eval", "check", SMOKE]);
    for k in ["HOME", "XDG_CONFIG_HOME", "XDG_STATE_HOME", "TMUX_TMPDIR"] {
        cmd.env_remove(k);
    }
    let out = cmd.output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
}

#[test]
fn programs_that_differ_only_in_case_are_refused_together() {
    let s = Suite::new();
    // The same program twice is how a case answers two calls.
    s.append_to_case("\n[[command]]\nargv = [\"gh\", \"pr\", \"list\"]\n");
    s.plan();
    s.append_to_case("\n[[command]]\nargv = [\"GH\", \"pr\", \"view\"]\n");
    let err = s.problems();
    let line = line_about(&err, &format!("{CASE}/case.toml"), "command[3].argv[0]");
    assert!(line.contains("in another letter case"), "{line}");
}

#[test]
fn paths_a_stub_cannot_write_together_are_refused() {
    let case = format!("{CASE}/case.toml");
    for (other, key, why) in [
        ("src", "stub.write.src/lib.rs", "is under another path"),
        ("SRC", "stub.write.src/lib.rs", "is under another path"),
        (
            "src/lib.rs/a/b",
            "stub.write.src/lib.rs/a/b",
            "is under another path",
        ),
        ("src/LIB.rs", "stub.write.src/lib.rs", "is the same file"),
    ] {
        let s = Suite::new();
        let two = format!("write = {{ \"{other}\" = \"fixtures/fixed-lib.rs\", ");
        s.edit(&case, "write = { ", &two);
        let err = s.problems();
        let line = line_about(&err, &case, &format!("{key}: "));
        assert!(line.contains(why), "{other}: {line}");
    }
    let s = Suite::new();
    let two = "write = { \"src/lib.rs.orig\" = \"fixtures/fixed-lib.rs\", ";
    s.edit(&case, "write = { ", two);
    s.plan();
}

#[test]
fn finder_files_are_not_part_of_a_suite() {
    let s = Suite::new();
    for dir in ["", "cases", CASE, "cases/reads-the-issue/files"] {
        fs::write(s.dir.join(dir).join(".DS_Store"), [0, 1, 0xff]).unwrap();
    }
    assert!(s.plan().ends_with("1 case, 0 under local: ok\n"));

    // Only as a regular file.
    let s = Suite::new();
    fs::create_dir(s.dir.join(".DS_Store")).unwrap();
    line_about(&s.problems(), "smoke/.DS_Store", "unknown entry");
}
