//! `pitwall eval check` with the built binary, on copies of the committed suite: one test for each
//! rule of "Validation" in `docs/design/evals.md` 2.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;

use common::Home;

const SMOKE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/evals/smoke");
const CASE: &str = "cases/reads-the-issue";

/// A copy of the committed suite in its own home, to break one rule at a time.
struct Suite {
    home: Home,
    dir: PathBuf,
}

impl Suite {
    fn new() -> Self {
        let home = Home::new();
        let dir = home.path().join("smoke");
        copy_dir(Path::new(SMOKE), &dir);
        Self { home, dir }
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
    std::os::unix::fs::symlink(&outside, s.case().join("files/link.txt")).unwrap();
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
    assert!(line.contains("goes under local/"), "{line}");
    assert!(!err.contains(&token), "the secret is repeated: {err}");

    // In a value of an unknown key of case.toml, it is not repeated either.
    let s = Suite::new();
    s.append_to_case(&format!("\ntoken = \"{token}\"\n"));
    let err = s.problems();
    assert!(err.contains("looks like a GitHub token"), "{err}");
    assert!(err.contains("unknown field `token`"), "{err}");
    assert!(!err.contains(&token), "the secret is repeated: {err}");
}

#[test]
fn a_secret_shape_under_local_passes() {
    let s = Suite::new();
    let local = s.dir.join("local/from-a-real-issue");
    copy_dir(&s.case(), &local);
    fs::write(
        local.join("fixtures/issue-42.txt"),
        format!("token: {}\n", fake_token()),
    )
    .unwrap();
    let out = s.check();
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(stdout.contains("from-a-real-issue (local)"), "{stdout}");
    assert!(stdout.ends_with("2 cases, 1 under local: ok\n"), "{stdout}");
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
