//! `pitwall graph` (`docs/design/code-graph.md`): who calls a symbol, what a change can affect and
//! which tests reach a file, answered about the git worktree of the current folder by codegraph,
//! an engine the user installs.
//!
//! Everything the engine prints comes from the repository, so it is data: cleaned before it is
//! shown, and never a choice of program or path. The engine exits 0 when it does not know a
//! symbol, so an answer is what parses as one, whatever the exit status.

use std::env;
use std::ffi::{OsStr, OsString};
use std::fmt::Write as _;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use clap::Subcommand;
use serde::Deserialize;
use serde::de::DeserializeOwned;

use crate::app::{self, APP};
use crate::display::display_safe;
use crate::github::gh::{Fail, capture, stop};
use crate::github::git::git;
use crate::lock;

const ENGINE: &str = "codegraph";
/// Where the engine keeps a project's index, at the root of the worktree.
const INDEX_DIR: &str = ".codegraph";
/// The first index of a large repository takes minutes. Too low, and it never gets one.
const BUILD_TIMEOUT: Duration = Duration::from_secs(20 * 60);
/// A question, or a sync of what changed since the last one.
const QUERY_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_STDOUT: usize = 8 << 20;
/// Callers asked for under each definition. An agent reads them all, so a symbol with more is
/// better narrowed than listed; the answer says when there are more.
const MAX_CALLERS: &str = "--limit=100";

const LIMITS: &str = "A graph misses calls through function pointers, reflection, some macros, \
                      HTTP, queues and SQL. Check with grep before you call code unused.";

#[derive(Subcommand)]
pub enum GraphCommand {
    /// Ask about the code: source, call paths and uses of what the question names.
    Ask {
        #[arg(required = true)]
        question: Vec<String>,
    },
    /// The functions and methods that call a symbol.
    Callers {
        #[command(flatten)]
        symbol: Symbol,
    },
    /// What a change to a symbol can affect: its callers and theirs.
    Impact {
        #[command(flatten)]
        symbol: Symbol,
    },
    /// The test files that reach these files through imports.
    Tests {
        #[arg(required = true)]
        files: Vec<PathBuf>,
    },
    /// The engine, and the state of this worktree's index. Changes nothing.
    Status,
    /// Print a SKILL.md that teaches an agent these commands.
    Skill,
}

#[derive(clap::Args)]
pub struct Symbol {
    /// The name, as the code writes it.
    #[arg(value_name = "SYMBOL")]
    name: String,
    /// Only the definition in this file: a path from the root of the worktree, or its end.
    #[arg(long, value_name = "PATH")]
    file: Option<String>,
}

const SKILL: &str = include_str!("graph_skill.md");

/// Whether the engine is there, so a brief does not send an agent to a command that cannot answer.
pub fn is_installed() -> bool {
    find_engine(
        env::var_os(app::env("CODEGRAPH")),
        env::var_os("PATH").as_deref(),
    )
    .is_ok_and(|p| p.is_file())
}

/// The text that answers `command` for the worktree of the current folder.
pub fn run(command: &GraphCommand) -> Result<String> {
    if let GraphCommand::Skill = command {
        return Ok(SKILL.to_owned());
    }
    let cwd = env::current_dir().context("reading the current folder")?;
    let engine = Engine {
        program: find_engine(
            env::var_os(app::env("CODEGRAPH")),
            env::var_os("PATH").as_deref(),
        )?,
        root: worktree_root(&cwd)?,
    };
    check_index_dir(&engine.root)?;
    if let GraphCommand::Status = command {
        return Ok(status_text(&engine.program, &engine.status()?));
    }
    // Before the index, which can take minutes.
    let files = match command {
        GraphCommand::Tests { files } => files
            .iter()
            .map(|f| in_worktree(&engine.root, f))
            .collect::<Result<Vec<_>>>()?,
        _ => Vec::new(),
    };
    engine.refresh()?;
    let mut out = match command {
        GraphCommand::Ask { question } => {
            let text = engine.run(["explore", "--", &question.join(" ")], QUERY_TIMEOUT)?;
            format!("{}\n", display_safe(text.trim_end(), true))
        }
        GraphCommand::Callers { symbol } => {
            callers_text(&engine.symbol("callers", &[MAX_CALLERS], symbol)?)
        }
        GraphCommand::Impact { symbol } => impact_text(&engine.symbol("impact", &[], symbol)?),
        GraphCommand::Tests { .. } => {
            let args = ["affected", "--json", "--"].into_iter();
            let text = engine.run(args.chain(files.iter().map(String::as_str)), QUERY_TIMEOUT)?;
            tests_text(&answer(&text)?)
        }
        GraphCommand::Status | GraphCommand::Skill => unreachable!("answered above"),
    };
    out.push_str(&format!("\n{LIMITS}\n"));
    Ok(out)
}

/// `named` (`$PITWALL_CODEGRAPH`), else the engine on `path`. Relative folders and paths are not
/// used: the engine starts in the worktree, where one would let the repository supply it.
fn find_engine(named: Option<OsString>, path: Option<&OsStr>) -> Result<PathBuf> {
    if let Some(named) = named {
        let named = PathBuf::from(named);
        if !named.is_absolute() {
            bail!("{} must be an absolute path", app::env("CODEGRAPH"));
        }
        return Ok(named);
    }
    path.into_iter()
        .flat_map(env::split_paths)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(ENGINE))
        .find(|p| p.is_file())
        .with_context(|| {
            format!(
                "{ENGINE} is not on PATH. `{APP} graph` needs it: install it from \
                 https://github.com/colbymchenry/codegraph, or set {} to its path",
                app::env("CODEGRAPH")
            )
        })
}

fn worktree_root(cwd: &Path) -> Result<PathBuf> {
    let mut out = git(cwd, &["rev-parse", "--show-toplevel"])
        .with_context(|| format!("`{APP} graph` works in a git worktree"))?;
    if out.last() == Some(&b'\n') {
        out.pop();
    }
    let root = PathBuf::from(OsString::from_vec(out));
    root.canonicalize()
        .with_context(|| format!("reading {}", root.display()))
}

/// Refuses an index folder that a repository could have supplied. The engine writes through a
/// symlink, wherever it points, and answers from a committed index as if it had made it.
fn check_index_dir(root: &Path) -> Result<()> {
    let dir = root.join(INDEX_DIR);
    // Any letter case: on macOS they are all the same folder.
    let tracked = git(root, &["ls-files", "-z", "--", ":(top,icase).codegraph"])?;
    if !tracked.is_empty() {
        bail!(
            "git tracks {INDEX_DIR} in this repository, so its index is not one made here: remove \
             it from git first (`git rm -r --cached {INDEX_DIR}`) and delete the folder"
        );
    }
    match fs::symlink_metadata(&dir) {
        Ok(m) if !m.is_dir() => bail!("{} is not a folder: remove it", dir.display()),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("reading {}", dir.display())),
    }
}

/// `file` as a path from `root`. The engine takes any path and finds no test for one it does not
/// know, so a typo would read as "no tests".
fn in_worktree(root: &Path, file: &Path) -> Result<String> {
    let full = file
        .canonicalize()
        .with_context(|| format!("reading {}", file.display()))?;
    let inside = full
        .strip_prefix(root)
        .with_context(|| format!("{} is outside this worktree", file.display()))?;
    inside
        .to_str()
        .map(str::to_owned)
        .with_context(|| format!("{} is not UTF-8", file.display()))
}

struct Engine {
    program: PathBuf,
    root: PathBuf,
}

impl Engine {
    /// Makes the index, or brings it up to date with the files as they are now. One process at a
    /// time in a worktree: the engine fails when another one is writing.
    fn refresh(&self) -> Result<()> {
        let dir = self.root.join(INDEX_DIR);
        let _lock = lock::exclusive(&dir.join(APP))?;
        // The engine writes the same file. This covers the lock when the engine fails first.
        let ignore = dir.join(".gitignore");
        if !ignore.exists() {
            fs::write(&ignore, "*\n").with_context(|| format!("writing {}", ignore.display()))?;
        }
        let (args, timeout): (&[&str], _) = match self.status() {
            Ok(s) if !s.initialized => (&["init", "--yes", "--local-only"], BUILD_TIMEOUT),
            Ok(s) if s.index.as_ref().is_some_and(Index::is_whole) => {
                (&["sync", "--quiet"], QUERY_TIMEOUT)
            }
            // Cut short, damaged, or made by another version.
            _ => (&["index", "--quiet"], BUILD_TIMEOUT),
        };
        if timeout == BUILD_TIMEOUT {
            eprintln!("{APP}: indexing this worktree; a large one takes minutes");
        }
        self.run(args, timeout).map(drop).with_context(|| {
            format!(
                "the index is not up to date, so there is no answer. If this goes on, delete {}",
                dir.display()
            )
        })
    }

    fn status(&self) -> Result<Status> {
        answer(&self.run(["status", "--json"], QUERY_TIMEOUT)?)
    }

    fn symbol(&self, command: &str, extra: &[&str], symbol: &Symbol) -> Result<Found> {
        let file = symbol.file.as_ref().map(|f| format!("--file={f}"));
        let args = [command, "--json"]
            .into_iter()
            .chain(extra.iter().copied())
            .chain(file.as_deref())
            .chain(["--", &symbol.name]);
        let found: Found = answer(&self.run(args, QUERY_TIMEOUT)?)?;
        if found.filtered_out {
            bail!(
                "no definition of {} is in a file that ends in {}. It is defined in {}",
                display_safe(&symbol.name, false),
                display_safe(symbol.file.as_deref().unwrap_or_default(), false),
                found
                    .definitions
                    .iter()
                    .map(|d| display_safe(&d.definition.file_path, false))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        Ok(found)
    }

    /// What the engine prints, run in the worktree with nothing it could send or leave running.
    fn run<'a>(
        &self,
        args: impl IntoIterator<Item = &'a (impl AsRef<str> + ?Sized + 'a)>,
        timeout: Duration,
    ) -> Result<String> {
        let args: Vec<&str> = args.into_iter().map(AsRef::as_ref).collect();
        let shown = format!("{ENGINE} {}", args.first().copied().unwrap_or_default());
        let mut child = Command::new(&self.program)
            .args(&args)
            .current_dir(&self.root)
            // Its workers go with it on a timeout.
            .process_group(0)
            // Off whatever the user's own setting is: no usage statistics, no update check.
            .env("DO_NOT_TRACK", "1")
            .env("CODEGRAPH_TELEMETRY", "0")
            .env("CODEGRAPH_NO_DAEMON", "1")
            .env("NO_COLOR", "1")
            // It would move the index away from the folder that was checked.
            .env_remove("CODEGRAPH_DIR")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("running {}", self.program.display()))?;
        let deadline = Instant::now() + timeout;
        let ended = capture(&mut child, deadline, MAX_STDOUT).and_then(|out| {
            loop {
                match child.try_wait() {
                    Ok(Some(status)) => return Ok((status, out)),
                    Ok(None) if Instant::now() < deadline => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Ok(None) => return Err(Fail::Timeout),
                    Err(e) => return Err(Fail::Io(e)),
                }
            }
        });
        let (status, out) = ended.map_err(|fail| {
            stop(&mut child);
            match fail {
                Fail::Timeout => anyhow!("{shown}: no answer in {} s", timeout.as_secs()),
                Fail::TooLarge => anyhow!("{shown}: more than {MAX_STDOUT} bytes of output"),
                Fail::Io(e) => anyhow!(e).context(format!("reading the output of {shown}")),
            }
        })?;
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        if !status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            let said = [stderr.trim(), stdout.trim()]
                .into_iter()
                .find(|s| !s.is_empty())
                .unwrap_or("no message");
            bail!("{shown} failed ({status}): {said}");
        }
        Ok(stdout)
    }
}

/// The JSON the engine was asked for. In its place it prints a sentence, such as `Symbol "x" not
/// found`, and still exits 0.
fn answer<T: DeserializeOwned>(text: &str) -> Result<T> {
    let text = text.trim();
    if !text.starts_with('{') {
        bail!("{ENGINE}: {}", text.trim_start_matches(['ℹ', ' ']));
    }
    serde_json::from_str(text).with_context(|| {
        format!("{ENGINE}'s answer has a shape {APP} does not know: is it version 1.6 or later?")
    })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Status {
    initialized: bool,
    version: String,
    file_count: Option<u64>,
    pending_changes: Option<Pending>,
    index: Option<Index>,
}

#[derive(Deserialize)]
struct Pending {
    added: u64,
    modified: u64,
    removed: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Index {
    state: String,
    reindex_recommended: bool,
}

impl Index {
    fn is_whole(&self) -> bool {
        self.state == "complete" && !self.reindex_recommended
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Found {
    /// `--file` matched no definition, and these are all of them.
    filtered_out: bool,
    definitions: Vec<Definition>,
}

#[derive(Deserialize)]
struct Definition {
    definition: Node,
    #[serde(default)]
    callers: Vec<Node>,
    #[serde(default)]
    affected: Vec<Node>,
    total: Option<u64>,
    #[serde(default)]
    truncated: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Node {
    id: String,
    name: String,
    qualified_name: Option<String>,
    kind: String,
    file_path: String,
    start_line: u64,
    /// Where it makes the call, for a caller.
    #[serde(default)]
    lines: Vec<u64>,
}

impl Node {
    /// `src/a.rs:12,40 function poll`, the shape grep prints, so an agent can open it.
    fn line(&self) -> String {
        let at = if self.lines.is_empty() {
            self.start_line.to_string()
        } else {
            let lines: Vec<String> = self.lines.iter().map(u64::to_string).collect();
            lines.join(",")
        };
        let name = self.qualified_name.as_ref().unwrap_or(&self.name);
        display_safe(
            &format!("{}:{at} {} {name}", self.file_path, self.kind),
            false,
        )
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Affected {
    affected_tests: Vec<String>,
}

fn callers_text(found: &Found) -> String {
    let mut out = String::new();
    for d in &found.definitions {
        let callers: Vec<&Node> = d.callers.iter().collect();
        section(&mut out, &d.definition, "callers", &callers);
        if d.truncated {
            let total = d.total.map_or("more".into(), |n| n.to_string());
            let _infallible = writeln!(out, "  … {total} in all: narrow it with `ask`");
        }
    }
    out
}

fn impact_text(found: &Found) -> String {
    let mut out = String::new();
    for d in &found.definitions {
        // The engine counts the symbol among what it affects.
        let others: Vec<&Node> = d
            .affected
            .iter()
            .filter(|n| n.id != d.definition.id)
            .collect();
        section(&mut out, &d.definition, "affected", &others);
    }
    out
}

fn section(out: &mut String, definition: &Node, what: &str, nodes: &[&Node]) {
    out.push_str(&definition.line());
    if nodes.is_empty() {
        out.push_str(&format!("\n  no {what} found\n"));
        return;
    }
    out.push_str(&format!("\n  {what}: {}\n", nodes.len()));
    for n in nodes {
        out.push_str(&format!("  {}\n", n.line()));
    }
}

fn tests_text(found: &Affected) -> String {
    if found.affected_tests.is_empty() {
        return "no test file reaches these files through imports\n".into();
    }
    found
        .affected_tests
        .iter()
        .map(|t| format!("{}\n", display_safe(t, false)))
        .collect()
}

fn status_text(program: &Path, s: &Status) -> String {
    let index = match (&s.index, &s.pending_changes) {
        _ if !s.initialized => "none yet: the first question makes it".into(),
        (Some(i), Some(p)) if i.is_whole() => {
            let files = s.file_count.unwrap_or_default();
            match p.added + p.modified + p.removed {
                0 => format!("{files} files, up to date"),
                n => format!("{files} files, {n} changed since: the next question syncs them"),
            }
        }
        _ => "not whole: the next question rebuilds it".into(),
    };
    display_safe(
        &format!(
            "engine: {ENGINE} {} ({})\nindex: {index}\n",
            s.version,
            program.display()
        ),
        true,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_relative_folder_or_path_never_supplies_the_engine() {
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join(ENGINE);
        fs::write(&program, "").unwrap();
        let path = env::join_paths([Path::new("."), Path::new("bin"), dir.path()]).unwrap();
        assert_eq!(find_engine(None, Some(&path)).unwrap(), program);
        assert!(find_engine(None, Some(OsStr::new(".:bin"))).is_err());
        let e = find_engine(Some("./codegraph".into()), Some(&path)).unwrap_err();
        assert!(e.to_string().contains("absolute"), "{e}");
    }

    #[test]
    fn a_sentence_in_place_of_json_is_the_error() {
        let e = answer::<Affected>("ℹ Symbol \"nope\" not found\n")
            .err()
            .unwrap();
        assert_eq!(e.to_string(), "codegraph: Symbol \"nope\" not found");
        let e = answer::<Affected>("{\"other\": 1}").err().unwrap();
        assert!(e.to_string().contains("does not know"), "{e}");
    }
}
