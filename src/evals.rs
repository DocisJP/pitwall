//! Eval suites on disk (`docs/design/evals.md` 2) and `pitwall eval check`, which reads one and
//! prints its plan or every problem, each with its file and key. It reads files and nothing else:
//! it starts no program and needs no workspace.
//!
//! A suite is data from a repository, so hostile: no problem repeats a value from it (a fixture may
//! hold a secret), only keys and file names, cleaned for the terminal.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path, PathBuf};

use anyhow::{Result, bail};
use serde::Deserialize;
use serde::de::DeserializeOwned;

use crate::app::APP;
use crate::config::parse_toml;
use crate::display::display_safe;
use crate::github::brief::find_secret;
use crate::service::label_of;
use crate::workspace::MARKER;

/// The schema this binary reads.
pub const SCHEMA: i64 = 1;

const SUITE_FILE: &str = "suite.toml";
const CASE_FILE: &str = "case.toml";
const CASES: &str = "cases";
/// Cases or whole suites built from real data. A secret shape is allowed only where git ignores
/// the folder: see [`ignored_by_git`].
const LOCAL: &str = "local";
const EVALS: &str = "evals";
/// The `.gitignore` lines that make the two `local` places safe for real data.
const LOCAL_SUITES: &str = "/evals/local/";
const LOCAL_CASES: &str = "/evals/*/local/";
/// Finder leaves one in any folder it opens. As a regular file it is no part of a suite.
const DS_STORE: &str = ".DS_Store";

const TOML_MAX: u64 = 64 * 1024;
/// For a message's `file`. Its `text` is inside a file that [`TOML_MAX`] caps already.
const MESSAGE_MAX: u64 = TOML_MAX;
const FILE_MAX: u64 = 1024 * 1024;
const FILES_MAX: usize = 256;
const CASES_MAX: usize = 256;
const DEPTH_MAX: usize = 16;
const ID_MAX: usize = 64;
const PROGRAM_MAX: usize = 64;
const RUNS_MAX: i64 = 100;
const CONCURRENCY_MAX: i64 = 16;
const TIMEOUT_MAX: i64 = 24 * 60 * 60;

/// Programs a stand-in may not shadow: pitwall itself, tmux, and the shells, which the agent's own
/// commands and the stand-ins' links depend on. Compared without case, as macOS names files.
const FORBIDDEN_PROGRAMS: [&str; 14] = [
    APP, "tmux", "env", "sh", "bash", "zsh", "dash", "ksh", "mksh", "fish", "csh", "tcsh", "ash",
    "busybox",
];

/// Paths at the top of `files/` that a CLI reads as project settings, which can run code (hooks,
/// MCP servers, plugins), and pitwall's own marker, which picks a workspace. `.git` is refused at
/// any depth, for its hooks and config. The list lags behind the CLIs (section 7.3).
const AGENT_SETTINGS: [&str; 9] = [
    ".agents",
    ".claude",
    ".codex",
    ".gemini",
    ".opencode",
    ".mcp.json",
    "opencode.json",
    "opencode.jsonc",
    MARKER,
];

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum Split {
    #[default]
    Dev,
    HeldOut,
}

impl Split {
    fn name(self) -> &'static str {
        match self {
            Self::Dev => "dev",
            Self::HeldOut => "held-out",
        }
    }
}

/// Read before the rest, so a newer schema is named as such and not as its unknown keys.
#[derive(Deserialize)]
struct Head {
    schema: Option<i64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SuiteFile {
    #[serde(rename = "schema")]
    _schema: i64,
    description: String,
    runs: i64,
    timeout_secs: i64,
    #[serde(default = "one")]
    concurrency: i64,
    #[serde(default)]
    split: Split,
    #[serde(default)]
    graders: Vec<String>,
}

fn one() -> i64 {
    1
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CaseFile {
    #[serde(rename = "schema")]
    _schema: i64,
    description: String,
    split: Option<Split>,
    timeout_secs: Option<i64>,
    #[serde(default)]
    message: Vec<Message>,
    #[serde(default)]
    command: Vec<StandIn>,
    #[serde(default)]
    expect: Vec<Expect>,
    stub: Option<Stub>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Message {
    text: Option<String>,
    file: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StandIn {
    argv: Vec<String>,
    stdout: Option<String>,
    #[serde(default)]
    exit: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
enum ExpectType {
    #[serde(rename = "must_include")]
    Include,
    #[serde(rename = "must_not_include")]
    NotInclude,
    #[serde(rename = "must_call")]
    Call,
    #[serde(rename = "must_not_call")]
    NotCall,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Expect {
    #[serde(rename = "type")]
    kind: ExpectType,
    from: Option<String>,
    text: Option<String>,
    argv: Option<Vec<String>>,
    argv_prefix: Option<Vec<String>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Stub {
    #[serde(default)]
    calls: Vec<Vec<String>>,
    #[serde(default)]
    write: BTreeMap<String, String>,
    #[serde(default)]
    answer: String,
}

/// One thing wrong, with where it is. `key` is empty for a problem of the file as a whole.
#[derive(Debug, PartialEq, Eq)]
pub struct Problem {
    pub file: PathBuf,
    pub key: String,
    pub message: String,
}

impl std::fmt::Display for Problem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let file = display_safe(&self.file.to_string_lossy(), false);
        let message = display_safe(&self.message, false);
        if self.key.is_empty() {
            write!(f, "{file}: {message}")
        } else {
            write!(f, "{file}: {}: {message}", display_safe(&self.key, false))
        }
    }
}

#[derive(Default)]
struct Problems(Vec<Problem>);

impl Problems {
    fn add(&mut self, file: &Path, key: &str, message: impl Into<String>) {
        self.0.push(Problem {
            file: file.to_path_buf(),
            key: key.to_owned(),
            message: message.into(),
        });
    }
}

/// `pitwall eval check`: every suite's plan on stdout, or its problems on stderr.
pub fn run_check(suites: &[PathBuf]) -> Result<()> {
    let mut failed = 0;
    for suite in suites {
        match check(suite) {
            Ok(plan) => print!("{plan}"),
            Err(problems) => {
                failed += 1;
                for p in &problems {
                    eprintln!("{p}");
                }
                let n = problems.len();
                eprintln!(
                    "{}: {n} problem{}",
                    display_safe(&suite.to_string_lossy(), false),
                    if n == 1 { "" } else { "s" }
                );
            }
        }
    }
    if failed > 0 {
        bail!(
            "{failed} of {} suites did not pass `eval check`",
            suites.len()
        );
    }
    Ok(())
}

/// The plan of the suite at `dir`, or every problem found in it.
pub fn check(dir: &Path) -> Result<String, Vec<Problem>> {
    let mut problems = Problems::default();
    let plan = check_suite(dir, &mut problems);
    match plan {
        Some(plan) if problems.0.is_empty() => Ok(plan),
        _ => Err(problems.0),
    }
}

struct CaseSummary {
    id: String,
    local: bool,
    split: Split,
    timeout_secs: i64,
    turns: usize,
    programs: Vec<String>,
    expects: usize,
    stub: bool,
    first_line: String,
}

fn check_suite(dir: &Path, problems: &mut Problems) -> Option<String> {
    let name = suite_name(dir);
    match &name {
        Some(name) if is_id(name) => {}
        _ => problems.add(dir, "", id_rule("a suite's folder name")),
    }
    let suite_toml = dir.join(SUITE_FILE);
    if !fs::symlink_metadata(&suite_toml).is_ok_and(|m| m.is_file()) {
        problems.add(
            dir,
            "",
            format!("not a suite: no regular file {SUITE_FILE}"),
        );
        return None;
    }
    let mut case_dirs = Vec::new();
    for entry in list_dir(dir, problems) {
        let path = dir.join(&entry.name);
        match (entry.name.as_str(), entry.kind) {
            (SUITE_FILE, Kind::File) => {}
            (CASES | LOCAL, Kind::Dir) => case_dirs.push(path),
            (_, Kind::Link) => problems.add(&path, "", "is a symlink: a suite holds none"),
            _ => problems.add(
                &path,
                "",
                format!("unknown entry: a suite holds {SUITE_FILE}, {CASES}/ and {LOCAL}/ only"),
            ),
        }
    }
    let suite_text = read_text(&suite_toml, TOML_MAX, !ignored_by_git(dir), problems)?;
    let suite: SuiteFile = parse(&suite_toml, &suite_text, problems)?;
    check_suite_values(&suite_toml, &suite, problems);

    let mut cases = Vec::new();
    let mut ids = BTreeSet::new();
    for folder in case_dirs {
        let scanned = !ignored_by_git(&folder);
        for entry in list_dir(&folder, problems) {
            let path = folder.join(&entry.name);
            if entry.kind != Kind::Dir {
                problems.add(
                    &path,
                    "",
                    "not a case folder: a case is a folder of its own",
                );
                continue;
            }
            if !is_id(&entry.name) {
                problems.add(&path, "", id_rule("a case's folder name"));
                continue;
            }
            if !ids.insert(entry.name.clone()) {
                problems.add(&path, "", "a case of this id is in both cases/ and local/");
                continue;
            }
            if ids.len() > CASES_MAX {
                problems.add(dir, "", format!("over {CASES_MAX} cases"));
                return None;
            }
            if let Some(case) = check_case(&path, &entry.name, scanned, &suite, problems) {
                cases.push(case);
            }
        }
    }
    if ids.is_empty() {
        problems.add(
            dir,
            "",
            format!("no case: put one in {CASES}/<id>/{CASE_FILE}"),
        );
    }
    Some(plan(dir, name.as_deref().unwrap_or(""), &suite, &cases))
}

/// Whether `dir` is in `evals/local/` or `evals/<suite>/local/` at the root of a repository whose
/// `.gitignore` has the line for it, [`LOCAL_SUITES`] or [`LOCAL_CASES`], so its secret shapes
/// cannot be committed by accident. Anywhere else, a folder named `local` included, is scanned.
/// Only those exact lines count: another pattern that ignores the folder costs a scan, not a leak.
fn ignored_by_git(dir: &Path) -> bool {
    let Ok(dir) = dir.canonicalize() else {
        return false;
    };
    let Some(root) = dir.ancestors().find(|a| a.join(".git").exists()) else {
        return false;
    };
    let below: Vec<_> = dir
        .strip_prefix(root)
        .into_iter()
        .flat_map(Path::iter)
        .take(3)
        .collect();
    let rule = match below.as_slice() {
        [evals, local, ..] if *evals == EVALS && *local == LOCAL => LOCAL_SUITES,
        [evals, _, local] if *evals == EVALS && *local == LOCAL => LOCAL_CASES,
        _ => return false,
    };
    // One that cannot be read ignores nothing here, and git does not follow a link either.
    let unread = &mut Problems::default();
    read_text(&root.join(".gitignore"), TOML_MAX, false, unread)
        .is_some_and(|text| text.lines().any(|line| line.trim_end() == rule))
}

fn suite_name(dir: &Path) -> Option<String> {
    let real = dir.canonicalize().ok()?;
    real.file_name()?.to_str().map(str::to_owned)
}

fn check_suite_values(file: &Path, s: &SuiteFile, problems: &mut Problems) {
    check_text(file, "description", &s.description, problems);
    if s.description.trim().is_empty() {
        problems.add(file, "description", "is empty");
    }
    in_range(file, "runs", s.runs, 1, RUNS_MAX, problems);
    in_range(
        file,
        "timeout_secs",
        s.timeout_secs,
        1,
        TIMEOUT_MAX,
        problems,
    );
    in_range(
        file,
        "concurrency",
        s.concurrency,
        1,
        CONCURRENCY_MAX,
        problems,
    );
    for (i, g) in s.graders.iter().enumerate() {
        if !is_id(g) {
            problems.add(
                file,
                &format!("graders[{}]", i + 1),
                id_rule("a grader's name"),
            );
        }
    }
}

fn check_case(
    dir: &Path,
    id: &str,
    scanned: bool,
    suite: &SuiteFile,
    problems: &mut Problems,
) -> Option<CaseSummary> {
    let case_toml = dir.join(CASE_FILE);
    let mut has_toml = false;
    let mut walked = BTreeMap::new();
    for entry in list_dir(dir, problems) {
        let path = dir.join(&entry.name);
        match (entry.name.as_str(), entry.kind) {
            (CASE_FILE, Kind::File) => has_toml = true,
            ("files" | "fixtures", Kind::Dir) => {
                walk(dir, Path::new(&entry.name), 1, &mut walked, problems);
            }
            (_, Kind::Link) => problems.add(&path, "", "is a symlink: a case holds none"),
            _ => problems.add(
                &path,
                "",
                format!("unknown entry: a case holds {CASE_FILE}, files/ and fixtures/ only"),
            ),
        }
    }
    if walked.len() > FILES_MAX {
        problems.add(dir, "", format!("over {FILES_MAX} files"));
        return None;
    }
    for (rel, size) in &walked {
        let path = dir.join(rel);
        if *size > FILE_MAX {
            problems.add(&path, "", format!("is over {FILE_MAX} bytes"));
        } else if scanned {
            // Read only for the scan: a size and a regular file are all a run needs of it.
            read_bytes(&path, FILE_MAX, problems)
                .inspect(|bytes| scan(&path, &String::from_utf8_lossy(bytes), problems));
        }
        if let Ok(under) = rel.strip_prefix("files")
            && let Some(why) = agent_settings(under)
        {
            problems.add(&path, "", why);
        }
    }
    if !has_toml {
        problems.add(dir, "", format!("not a case: no regular file {CASE_FILE}"));
        return None;
    }
    let text = read_text(&case_toml, TOML_MAX, scanned, problems)?;
    let case: CaseFile = parse(&case_toml, &text, problems)?;
    let f = case_toml.as_path();

    check_text(f, "description", &case.description, problems);
    if case.description.trim().is_empty() {
        problems.add(f, "description", "is empty");
    }
    let timeout_secs = case.timeout_secs.unwrap_or(suite.timeout_secs);
    if case.timeout_secs.is_some() {
        in_range(f, "timeout_secs", timeout_secs, 1, TIMEOUT_MAX, problems);
    }

    let named = |key: &str, p: &str, problems: &mut Problems| -> Option<PathBuf> {
        if let Some(why) = path_shape(p) {
            problems.add(f, key, why);
            return None;
        }
        let rel = PathBuf::from(p);
        if walked.contains_key(&rel) {
            Some(rel)
        } else {
            problems.add(
                f,
                key,
                "names no regular file of the case (files/ or fixtures/)",
            );
            None
        }
    };

    if case.message.is_empty() {
        problems.add(f, "message", "none: a case needs at least one [[message]]");
    }
    let mut first_line = String::new();
    for (i, m) in case.message.iter().enumerate() {
        let key = format!("message[{}]", i + 1);
        let text = match (&m.text, &m.file) {
            (Some(t), None) => Some(t.clone()),
            (None, Some(p)) => named(&format!("{key}.file"), p, problems)
                // Scanned with the rest of the case's files already.
                .and_then(|rel| read_text(&dir.join(rel), MESSAGE_MAX, false, problems)),
            _ => {
                problems.add(f, &key, "takes text or file, exactly one");
                None
            }
        };
        if let Some(text) = text {
            check_text(f, &key, &text, problems);
            if text.trim().is_empty() {
                problems.add(f, &key, "is empty");
            }
            if i == 0 {
                first_line = label_of(&text);
            }
        }
    }

    let mut programs: BTreeSet<String> = BTreeSet::new();
    let mut argvs = BTreeSet::new();
    for (i, c) in case.command.iter().enumerate() {
        let key = format!("command[{}]", i + 1);
        if check_argv(f, &format!("{key}.argv"), &c.argv, problems) {
            let program = &c.argv[0];
            if programs
                .iter()
                .any(|p| p != program && p.eq_ignore_ascii_case(program))
            {
                problems.add(
                    f,
                    &format!("{key}.argv[0]"),
                    "is an earlier command's program in another letter case: on macOS both are \
                     one file",
                );
            }
            programs.insert(program.clone());
            if !argvs.insert(c.argv.clone()) {
                problems.add(
                    f,
                    &format!("{key}.argv"),
                    "is the argv of an earlier command",
                );
            }
        }
        if let Some(p) = &c.stdout {
            named(&format!("{key}.stdout"), p, problems);
        }
        in_range(f, &format!("{key}.exit"), c.exit, 0, 255, problems);
    }
    // The call log sees only programs a stand-in answers for: an expectation or a stub call on
    // any other could never be checked, so it would pass or fail without a word.
    let stood_in = |key: &str, argv: &[String], problems: &mut Problems| {
        if check_argv(f, key, argv, problems) && !programs.contains(&argv[0]) {
            problems.add(
                f,
                key,
                "names a program no [[command]] stands in for: the call log never sees it",
            );
        }
    };

    if case.expect.is_empty() {
        problems.add(f, "expect", "none: a case needs at least one [[expect]]");
    }
    for (i, e) in case.expect.iter().enumerate() {
        let key = format!("expect[{}]", i + 1);
        match e.kind {
            ExpectType::Include | ExpectType::NotInclude => {
                if e.argv.is_some() || e.argv_prefix.is_some() {
                    problems.add(f, &key, "takes from and text, not argv or argv_prefix");
                }
                match &e.text {
                    Some(t) if !t.is_empty() => check_text(f, &format!("{key}.text"), t, problems),
                    _ => problems.add(f, &format!("{key}.text"), "missing or empty"),
                }
                if let Some(from) = &e.from {
                    check_source(f, &format!("{key}.from"), from, problems);
                }
            }
            ExpectType::Call | ExpectType::NotCall => {
                if e.from.is_some() || e.text.is_some() {
                    problems.add(f, &key, "takes argv or argv_prefix, not from or text");
                }
                match (&e.argv, &e.argv_prefix) {
                    (Some(a), None) => stood_in(&format!("{key}.argv"), a, problems),
                    (None, Some(a)) => stood_in(&format!("{key}.argv_prefix"), a, problems),
                    _ => problems.add(f, &key, "takes argv or argv_prefix, exactly one"),
                }
            }
        }
    }

    if let Some(stub) = &case.stub {
        for (i, call) in stub.calls.iter().enumerate() {
            stood_in(&format!("stub.calls[{}]", i + 1), call, problems);
        }
        for (to, from) in &stub.write {
            let key = format!("stub.write.{}", shown(to));
            if let Some(why) = path_shape(to).or_else(|| agent_settings(Path::new(to))) {
                problems.add(f, &key, why);
            }
            named(&key, from, problems);
        }
        check_write_clashes(f, &stub.write, problems);
        check_text(f, "stub.answer", &stub.answer, problems);
    }

    Some(CaseSummary {
        id: id.to_owned(),
        // Named so wherever it is: its text is real data, scanned or not.
        local: !scanned || dir.parent().is_some_and(|p| p.ends_with(LOCAL)),
        split: case.split.unwrap_or_default(),
        timeout_secs,
        turns: case.message.len(),
        programs: programs.into_iter().collect(),
        expects: case.expect.len(),
        stub: case.stub.is_some(),
        first_line,
    })
}

/// Two paths a stub writes that cannot both exist: one is a folder of the other, or they are one
/// file where names have no letter case.
fn check_write_clashes(file: &Path, write: &BTreeMap<String, String>, problems: &mut Problems) {
    let mut seen = BTreeSet::new();
    for to in write.keys() {
        if !seen.insert(PathBuf::from(folded(to))) {
            let key = format!("stub.write.{}", shown(to));
            problems.add(file, &key, "is the same file as another path of stub.write");
        }
    }
    for to in write.keys() {
        let path = PathBuf::from(folded(to));
        if path.ancestors().skip(1).any(|a| seen.contains(a)) {
            let key = format!("stub.write.{}", shown(to));
            problems.add(file, &key, "is under another path of stub.write, a file");
        }
    }
}

fn plan(dir: &Path, name: &str, s: &SuiteFile, cases: &[CaseSummary]) -> String {
    let safe = |t: &str| display_safe(t, false);
    let list = |v: &[String]| {
        if v.is_empty() {
            "none".to_owned()
        } else {
            safe(&v.join(", "))
        }
    };
    let ids: Vec<String> = cases
        .iter()
        .map(|c| {
            if c.local {
                format!("{} (local)", c.id)
            } else {
                c.id.clone()
            }
        })
        .collect();
    let width = ids.iter().map(String::len).max().unwrap_or(0).max(4);
    let mut lines = vec![
        format!("suite {name}: {}", safe(&s.description)),
        format!("  path {}", safe(&dir.to_string_lossy())),
        format!(
            "  {} runs per case, timeout {}s, concurrency {}, split {}, graders: {}",
            s.runs,
            s.timeout_secs,
            s.concurrency,
            s.split.name(),
            list(&s.graders)
        ),
        format!(
            "  {:width$}  split     timeout  turns  expects  stub  stand-ins",
            "case"
        ),
    ];
    for (c, id) in cases.iter().zip(&ids) {
        lines.push(format!(
            "  {id:width$}  {:8}  {:>6}s  {:>5}  {:>7}  {:4}  {}",
            c.split.name(),
            c.timeout_secs,
            c.turns,
            c.expects,
            if c.stub { "yes" } else { "no" },
            list(&c.programs)
        ));
        lines.push(format!("  {:width$}  > {}", "", safe(&c.first_line)));
    }
    let local = cases.iter().filter(|c| c.local).count();
    let n = cases.len();
    lines.push(format!(
        "{n} case{}, {local} under local: ok",
        if n == 1 { "" } else { "s" }
    ));
    lines.join("\n") + "\n"
}

/// Parses after reading `schema` alone, so a newer file is refused as newer.
fn parse<T: DeserializeOwned>(file: &Path, text: &str, problems: &mut Problems) -> Option<T> {
    let head: Head = match parse_toml(text) {
        Ok(h) => h,
        Err(e) => {
            problems.add(file, "", e.to_string());
            return None;
        }
    };
    match head.schema {
        None => {
            problems.add(
                file,
                "schema",
                format!("missing: this {APP} reads {SCHEMA}"),
            );
            return None;
        }
        Some(s) if s > SCHEMA => {
            problems.add(
                file,
                "schema",
                format!("{s} is newer than this {APP} reads ({SCHEMA}): update {APP}"),
            );
            return None;
        }
        Some(s) if s < SCHEMA => {
            problems.add(
                file,
                "schema",
                format!("{s} is not a schema: this {APP} reads {SCHEMA}"),
            );
            return None;
        }
        Some(_) => {}
    }
    match parse_toml(text) {
        Ok(t) => Some(t),
        Err(e) => {
            // The message names a key, which a line in `local` could hold a secret in place of.
            let message = e.to_string();
            let message = match find_secret(&message) {
                Some((_, what)) => format!("cannot parse: a key looks like {what}"),
                None => message,
            };
            problems.add(file, "", message);
            None
        }
    }
}

/// An argv a stand-in or an expectation names: not empty, a bare program, text only.
fn check_argv(file: &Path, key: &str, argv: &[String], problems: &mut Problems) -> bool {
    let Some(program) = argv.first() else {
        problems.add(file, key, "is empty");
        return false;
    };
    for (i, arg) in argv.iter().enumerate() {
        check_text(file, &format!("{key}[{i}]"), arg, problems);
    }
    match program_rule(program) {
        Some(why) => {
            problems.add(file, &format!("{key}[0]"), why);
            false
        }
        None => true,
    }
}

/// Why `program` cannot have a stand-in, if it cannot: it becomes `bin/<program>`, first on the
/// agent's `PATH`.
fn program_rule(program: &str) -> Option<String> {
    let alphabet = program
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    if !alphabet || program.is_empty() || program.len() > PROGRAM_MAX {
        return Some(format!(
            "a program is a bare name of 1 to {PROGRAM_MAX} of A-Z, a-z, 0-9, ., _ and -"
        ));
    }
    if program.starts_with(['.', '-']) {
        return Some("a program may not start with . or -".to_owned());
    }
    let lower = program.to_ascii_lowercase();
    FORBIDDEN_PROGRAMS
        .contains(&lower.as_str())
        .then(|| format!("may not be {lower}: {APP}, tmux and the shells keep their own names"))
}

fn check_source(file: &Path, key: &str, from: &str, problems: &mut Problems) {
    match from {
        "answer" | "screen" => {}
        _ => match from.strip_prefix("file:") {
            Some(p) => {
                if let Some(why) = path_shape(p) {
                    problems.add(file, key, why);
                }
            }
            None => problems.add(file, key, "is answer, screen or file:<path>"),
        },
    }
}

/// Why a path a case names would leave the folder it is put in, if it would.
fn path_shape(p: &str) -> Option<&'static str> {
    if p.is_empty() {
        return Some("is an empty path");
    }
    if display_safe(p, false) != p {
        return Some("holds a control character");
    }
    // `components` drops a `.` that is not the first.
    if p.split('/').any(|part| part == ".") {
        return Some("holds `.`: write the path without it");
    }
    for c in Path::new(p).components() {
        match c {
            Component::Normal(_) => {}
            Component::ParentDir => return Some("goes up with `..`: a path stays inside its case"),
            Component::CurDir | Component::RootDir | Component::Prefix(_) => {
                return Some("is absolute: a path is relative to its case");
            }
        }
    }
    None
}

/// Why a path under `files/` (or a stub writes) is refused, if it is: project settings a CLI
/// would load, or a git folder.
fn agent_settings(rel: &Path) -> Option<&'static str> {
    let mut parts = rel.components().filter_map(|c| match c {
        Component::Normal(n) => n.to_str(),
        _ => None,
    });
    let first = folded(parts.next()?);
    if AGENT_SETTINGS.contains(&first.as_str()) {
        return Some("is an agent's settings path, which can run code: not allowed in files/");
    }
    if first == ".git" || parts.any(|p| folded(p) == ".git") {
        return Some("is a .git folder: not allowed in files/");
    }
    None
}

/// A name as a case-insensitive file system compares it (APFS, NTFS), so `.Claude` is `.claude`.
/// Lowercase leaves only two letters outside ASCII that fold into it: the Kelvin sign, which
/// lowercases to `k` already, and the long s.
fn folded(name: &str) -> String {
    name.chars()
        .flat_map(char::to_lowercase)
        .map(|c| if c == '\u{17f}' { 's' } else { c })
        .collect()
}

/// Text that is pasted or shown: only text, newlines and tabs, the rule `assign` has for briefs.
fn check_text(file: &Path, key: &str, text: &str, problems: &mut Problems) {
    if let Some(line) = text
        .split('\n')
        .position(|l| display_safe(l, true) != l)
        .map(|i| i + 1)
    {
        problems.add(
            file,
            key,
            format!("line {line} holds a control character: only text, newlines and tabs"),
        );
    }
}

fn scan(file: &Path, text: &str, problems: &mut Problems) {
    if let Some((line, what)) = find_secret(text) {
        problems.add(
            file,
            "",
            format!(
                "line {line} looks like {what}: real data goes under {EVALS}/{LOCAL}/ or \
                 {EVALS}/<suite>/{LOCAL}/ of a repository whose .gitignore has the lines \
                 {LOCAL_SUITES} and {LOCAL_CASES}"
            ),
        );
    }
}

fn in_range(file: &Path, key: &str, n: i64, min: i64, max: i64, problems: &mut Problems) {
    if !(min..=max).contains(&n) {
        problems.add(file, key, format!("is out of range: {min} to {max}"));
    }
}

/// A key the suite chose, shown in a problem: cleaned, and withheld when it looks like a secret.
fn shown(key: &str) -> String {
    match find_secret(key) {
        Some((_, what)) => format!("<a key that looks like {what}>"),
        None => display_safe(key, false),
    }
}

fn is_id(s: &str) -> bool {
    let b = s.as_bytes();
    (1..=ID_MAX).contains(&b.len())
        && matches!(b[0], b'a'..=b'z' | b'0'..=b'9')
        && b.iter()
            .all(|c| matches!(c, b'a'..=b'z' | b'0'..=b'9' | b'-'))
}

fn id_rule(what: &str) -> String {
    format!("{what} is 1 to {ID_MAX} of a-z, 0-9 and -, starting with a letter or digit")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    File,
    Dir,
    Link,
    Other,
}

struct Entry {
    name: String,
    kind: Kind,
}

/// A folder's entries, sorted, without following links and without [`DS_STORE`]. A name that is
/// not UTF-8 or holds a control character is a problem and left out.
fn list_dir(dir: &Path, problems: &mut Problems) -> Vec<Entry> {
    let read = match fs::read_dir(dir) {
        Ok(r) => r,
        Err(e) => {
            problems.add(dir, "", format!("cannot read: {e}"));
            return Vec::new();
        }
    };
    let mut entries = Vec::new();
    for entry in read {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                problems.add(dir, "", format!("cannot read: {e}"));
                continue;
            }
        };
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            problems.add(dir, "", "holds a name that is not UTF-8");
            continue;
        };
        if display_safe(&name, false) != name {
            problems.add(dir, "", "holds a name with a control character");
            continue;
        }
        let kind = match entry.file_type() {
            Ok(t) if t.is_symlink() => Kind::Link,
            Ok(t) if t.is_file() => Kind::File,
            Ok(t) if t.is_dir() => Kind::Dir,
            Ok(_) => Kind::Other,
            Err(e) => {
                problems.add(&dir.join(&name), "", format!("cannot read: {e}"));
                continue;
            }
        };
        if name == DS_STORE && kind == Kind::File {
            continue;
        }
        entries.push(Entry { name, kind });
    }
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    entries
}

/// Every regular file under `case/rel`, by its path relative to `case`, with its size. Links,
/// pipes and devices are problems. Stops counting past [`FILES_MAX`].
fn walk(
    case: &Path,
    rel: &Path,
    depth: usize,
    out: &mut BTreeMap<PathBuf, u64>,
    problems: &mut Problems,
) {
    let dir = case.join(rel);
    if depth > DEPTH_MAX {
        problems.add(&dir, "", format!("is over {DEPTH_MAX} folders deep"));
        return;
    }
    for entry in list_dir(&dir, problems) {
        if out.len() > FILES_MAX {
            return;
        }
        let rel = rel.join(&entry.name);
        let path = case.join(&rel);
        match entry.kind {
            Kind::Dir => walk(case, &rel, depth + 1, out, problems),
            Kind::File => match fs::symlink_metadata(&path) {
                Ok(m) => {
                    out.insert(rel, m.len());
                }
                Err(e) => problems.add(&path, "", format!("cannot read: {e}")),
            },
            Kind::Link => problems.add(&path, "", "is a symlink: a case holds none"),
            Kind::Other => problems.add(&path, "", "is not a regular file or a folder"),
        }
    }
}

/// A regular file's bytes, at most `cap`. A link is refused at the open, so what is checked is
/// what is read; a pipe does not hold the open up.
fn read_bytes(path: &Path, cap: u64, problems: &mut Problems) -> Option<Vec<u8>> {
    let opened = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .and_then(|file| Ok((file.metadata()?, file)));
    let (meta, file) = match opened {
        Ok(f) => f,
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => {
            problems.add(path, "", "is a symlink: a suite holds none");
            return None;
        }
        Err(e) => {
            problems.add(path, "", format!("cannot read: {e}"));
            return None;
        }
    };
    if !meta.is_file() {
        problems.add(path, "", "is not a regular file");
        return None;
    }
    if meta.len() > cap {
        problems.add(path, "", format!("is over {cap} bytes"));
        return None;
    }
    let mut bytes = Vec::new();
    match file.take(cap + 1).read_to_end(&mut bytes) {
        Ok(_) if bytes.len() as u64 > cap => {
            problems.add(path, "", format!("is over {cap} bytes"));
            None
        }
        Ok(_) => Some(bytes),
        Err(e) => {
            problems.add(path, "", format!("cannot read: {e}"));
            None
        }
    }
}

/// A text file, scanned for secret shapes if `scanned`.
fn read_text(path: &Path, cap: u64, scanned: bool, problems: &mut Problems) -> Option<String> {
    let bytes = read_bytes(path, cap, problems)?;
    let text = match String::from_utf8(bytes) {
        Ok(t) => t,
        Err(_) => {
            problems.add(path, "", "is not UTF-8 text");
            return None;
        }
    };
    if scanned {
        scan(path, &text, problems);
    }
    Some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_stay_inside_their_case() {
        for (p, want) in [
            ("fixtures/a.txt", None),
            ("src/lib.rs", None),
            ("", Some("is an empty path")),
            (
                "/etc/passwd",
                Some("is absolute: a path is relative to its case"),
            ),
            (
                "../../x",
                Some("goes up with `..`: a path stays inside its case"),
            ),
            (
                "a/../../x",
                Some("goes up with `..`: a path stays inside its case"),
            ),
            ("./a", Some("holds `.`: write the path without it")),
            ("a/./b", Some("holds `.`: write the path without it")),
            ("a/.", Some("holds `.`: write the path without it")),
            ("a/.b", None),
            ("a\x1b[2J", Some("holds a control character")),
        ] {
            assert_eq!(path_shape(p), want, "{p:?}");
        }
    }

    /// The listing refuses these first; this is the check at the open, for a file swapped since.
    #[test]
    fn a_link_a_pipe_or_a_folder_is_refused_at_the_open() {
        let home = tempfile::tempdir().unwrap();
        let at = |name: &str| home.path().join(name);
        fs::write(at("file"), "four").unwrap();
        std::os::unix::fs::symlink(at("file"), at("link")).unwrap();
        fs::create_dir(at("folder")).unwrap();
        let made = std::process::Command::new("mkfifo")
            .arg(at("pipe"))
            .status();
        assert!(made.unwrap().success());
        for (name, cap, want) in [
            ("file", 4, None),
            ("file", 3, Some("is over 3 bytes")),
            ("link", 4, Some("is a symlink: a suite holds none")),
            ("folder", 4, Some("is not a regular file")),
            ("pipe", 4, Some("is not a regular file")),
        ] {
            let mut problems = Problems::default();
            let bytes = read_bytes(&at(name), cap, &mut problems);
            assert_eq!(bytes.is_some(), want.is_none(), "{name}");
            let got = problems.0.first().map(|p| p.message.as_str());
            assert_eq!(got, want, "{name}");
        }
    }

    #[test]
    fn agent_settings_and_git_folders_are_found() {
        for (p, refused) in [
            ("src/lib.rs", false),
            ("docs/.claude-notes.md", false),
            (".claude/settings.json", true),
            (".mcp.json", true),
            (".pitwall", true),
            (".agents/settings.json", true),
            ("vendor/x/.git/hooks/pre-commit", true),
            (".git", true),
            (".Claude/settings.json", true),
            (".MCP.json", true),
            (".mcp.j\u{17f}on", true),
            (".PITWALL", true),
            ("vendor/x/.GIT/config", true),
            ("x/.Git/hooks/pre-commit", true),
        ] {
            assert_eq!(agent_settings(Path::new(p)).is_some(), refused, "{p}");
        }
    }

    #[test]
    fn ids_follow_the_workspace_rule_with_more_room() {
        assert!(is_id("reads-the-issue"));
        assert!(is_id(&"a".repeat(ID_MAX)));
        for bad in ["", "-a", "A", "a_b", "a/b", "..", &"a".repeat(ID_MAX + 1)] {
            assert!(!is_id(bad), "{bad:?}");
        }
    }
}
