//! The diff of an agent's branch or of a PR, as a model (`docs/design/github.md` 4.1 and 4.4).
//!
//! Diff text is hostile: a code comment in it can address whoever reads it, and a path or a line
//! can hold terminal escapes or bidi controls. It is parsed into data, matched against the owned
//! globs, and reaches a terminal only through [`printable`]. Nothing in it is decoded or obeyed:
//! a path git had to quote stays in git's quoted form.

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::assignments::Assignments;
use crate::config::Config;
use crate::github::gh::Gh;
use crate::github::git::{
    check_branch, check_sha, fetch, git_with, has_commit, no_filters, rev_parse, short,
};
use crate::github::{self, repo};

/// A file with more diff lines than this is listed but not shown.
pub const COLLAPSE_LINES: usize = 5_000;
/// A longer diff line keeps its first bytes; the rest is counted in [`Line::cut`].
const MAX_LINE_BYTES: usize = 16 << 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Added,
    Deleted,
    Modified,
    Renamed,
    Copied,
}

impl Status {
    fn letter(self) -> char {
        match self {
            Self::Added => 'A',
            Self::Deleted => 'D',
            Self::Modified => 'M',
            Self::Renamed => 'R',
            Self::Copied => 'C',
        }
    }
}

/// One file of a diff. Paths are as git printed them, without the `a/`/`b/` prefix; a path git
/// had to quote (a quote, a backslash or a control character in it) keeps its quotes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FileDiff {
    pub path: String,
    /// The path before a rename or the source of a copy.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub old_path: Option<String>,
    pub status: Status,
    pub added: usize,
    pub deleted: usize,
    pub binary: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub old_mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub new_mode: Option<String>,
    pub hunks: Vec<Hunk>,
}

impl FileDiff {
    fn new() -> Self {
        Self {
            path: String::new(),
            old_path: None,
            status: Status::Modified,
            added: 0,
            deleted: 0,
            binary: false,
            old_mode: None,
            new_mode: None,
            hunks: Vec::new(),
        }
    }

    /// Lines of diff, hunk headers excluded: what [`COLLAPSE_LINES`] is measured in.
    pub fn diff_lines(&self) -> usize {
        self.hunks.iter().map(|h| h.lines.len()).sum()
    }

    pub fn collapsed(&self) -> bool {
        self.diff_lines() > COLLAPSE_LINES
    }

    /// Both paths of a rename or copy, else the one.
    fn paths(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.path.as_str()).chain(self.old_path.as_deref())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Hunk {
    pub old_start: u64,
    pub old_lines: u64,
    pub new_start: u64,
    pub new_lines: u64,
    /// The function context git prints after the second `@@`, often empty.
    pub section: String,
    pub lines: Vec<Line>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LineKind {
    Context,
    Added,
    Deleted,
    /// `\ No newline at end of file`, about the line before it.
    NoNewline,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Line {
    pub kind: LineKind,
    /// The line without its `+`, `-` or space.
    pub text: String,
    /// Bytes left out past [`MAX_LINE_BYTES`].
    #[serde(skip_serializing_if = "is_zero")]
    pub cut: usize,
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

/// Parses `git diff` output: `diff --git` sections with extended headers, `---`/`+++`, hunks,
/// `Binary files … differ`. Anything that does not fit is an error rather than a guess.
pub fn parse(text: &[u8]) -> Result<Vec<FileDiff>> {
    let text = text.strip_suffix(b"\n").unwrap_or(text);
    let mut lines = text.split(|b| *b == b'\n').enumerate().peekable();
    let mut files = Vec::new();
    let mut cur: Option<FileDiff> = None;
    if text.is_empty() {
        return Ok(files);
    }
    while let Some((n, raw)) = lines.next() {
        let line = String::from_utf8_lossy(raw);
        if let Some(rest) = line.strip_prefix("diff --git ") {
            if let Some(done) = cur.take() {
                files.push(finish(done)?);
            }
            let mut f = FileDiff::new();
            if let Some(p) = header_path(rest) {
                f.path = p;
            }
            cur = Some(f);
            continue;
        }
        let Some(f) = cur.as_mut() else {
            bail!("diff line {} comes before any file header", n + 1);
        };
        if line.starts_with("@@") {
            let mut hunk = hunk_header(&line).with_context(|| format!("diff line {}", n + 1))?;
            read_hunk(&mut hunk, &mut lines, f)?;
            f.hunks.push(hunk);
        } else {
            file_header(f, &line);
        }
    }
    if let Some(done) = cur {
        files.push(finish(done)?);
    }
    Ok(files)
}

fn finish(f: FileDiff) -> Result<FileDiff> {
    if f.path.is_empty() {
        bail!("a file in the diff has no path git printed");
    }
    Ok(f)
}

/// The extended header lines between `diff --git` and the first hunk. Unknown ones are skipped:
/// they carry nothing the model holds.
fn file_header(f: &mut FileDiff, line: &str) {
    if let Some(m) = line.strip_prefix("new file mode ") {
        f.status = Status::Added;
        f.new_mode = Some(m.to_owned());
    } else if let Some(m) = line.strip_prefix("deleted file mode ") {
        f.status = Status::Deleted;
        f.old_mode = Some(m.to_owned());
    } else if let Some(m) = line.strip_prefix("old mode ") {
        f.old_mode = Some(m.to_owned());
    } else if let Some(m) = line.strip_prefix("new mode ") {
        f.new_mode = Some(m.to_owned());
    } else if let Some(p) = line.strip_prefix("rename from ") {
        f.status = Status::Renamed;
        f.old_path = Some(p.to_owned());
    } else if let Some(p) = line.strip_prefix("rename to ") {
        f.path = p.to_owned();
    } else if let Some(p) = line.strip_prefix("copy from ") {
        f.status = Status::Copied;
        f.old_path = Some(p.to_owned());
    } else if let Some(p) = line.strip_prefix("copy to ") {
        f.path = p.to_owned();
    } else if let Some(p) = line.strip_prefix("+++ ") {
        if let Some(p) = side_path(p, 'b') {
            f.path = p;
        }
    } else if let Some(p) = line.strip_prefix("--- ") {
        // The new side names the file, except for a deletion, whose `+++` is /dev/null.
        if f.path.is_empty()
            && let Some(p) = side_path(p, 'a')
        {
            f.path = p;
        }
    } else if line.starts_with("Binary files ") || line == "GIT binary patch" {
        f.binary = true;
    }
}

/// `a/src/x.rs` (or `"a/x\ty"`, maybe with the tab git adds after a name with a space) without
/// the side's prefix; `None` for /dev/null.
fn side_path(p: &str, side: char) -> Option<String> {
    let p = p.strip_suffix('\t').unwrap_or(p);
    if p == "/dev/null" {
        return None;
    }
    strip_side(p, side)
}

fn strip_side(token: &str, side: char) -> Option<String> {
    let prefix = format!("{side}/");
    if let Some(inner) = token.strip_prefix('"') {
        return inner.strip_prefix(&prefix).map(|rest| format!("\"{rest}"));
    }
    token.strip_prefix(&prefix).map(str::to_owned)
}

/// The path of `diff --git a/P b/P`, when both sides are the same path: a mode change or a binary
/// file has no `---`/`+++` to name it. With different sides the line is ambiguous (paths can hold
/// spaces), and `rename to` or `+++` names the file instead.
fn header_path(rest: &str) -> Option<String> {
    if rest.starts_with('"') {
        let end = quoted_end(rest)?;
        let (a, b) = (rest.get(..end)?, rest.get(end..)?.strip_prefix(' ')?);
        let (a, b) = (strip_side(a, 'a')?, strip_side(b, 'b')?);
        return (a == b).then_some(a);
    }
    // `a/P b/P`: 2 + len + 3 + len bytes.
    let len = rest.len().checked_sub(5)? / 2;
    let a = rest.get(2..2 + len)?;
    (rest.strip_prefix("a/")?.get(len..)? == format!(" b/{a}")).then(|| a.to_owned())
}

/// The byte index just past the closing quote of the quoted token `s` starts with.
fn quoted_end(s: &str) -> Option<usize> {
    let mut escaped = false;
    for (i, c) in s.char_indices().skip(1) {
        match c {
            _ if escaped => escaped = false,
            '\\' => escaped = true,
            '"' => return Some(i + 1),
            _ => {}
        }
    }
    None
}

/// `@@ -a[,b] +c[,d] @@[ section]`.
fn hunk_header(line: &str) -> Result<Hunk> {
    let bad = || format!("{:?} is not a hunk header", printable(line));
    let rest = line.strip_prefix("@@ -").with_context(bad)?;
    let (ranges, section) = rest.split_once(" @@").with_context(bad)?;
    let (old, new) = ranges.split_once(" +").with_context(bad)?;
    let range = |r: &str| -> Option<(u64, u64)> {
        match r.split_once(',') {
            Some((s, n)) => Some((s.parse().ok()?, n.parse().ok()?)),
            None => Some((r.parse().ok()?, 1)),
        }
    };
    let (old_start, old_lines) = range(old).with_context(bad)?;
    let (new_start, new_lines) = range(new).with_context(bad)?;
    Ok(Hunk {
        old_start,
        old_lines,
        new_start,
        new_lines,
        section: section.strip_prefix(' ').unwrap_or(section).to_owned(),
        lines: Vec::new(),
    })
}

/// The hunk's body, as many lines as its header counts: a removed line `-- x` or an added
/// `++ y` reads like a file header, so the shape of a line never ends a hunk.
fn read_hunk<'a>(
    hunk: &mut Hunk,
    lines: &mut std::iter::Peekable<impl Iterator<Item = (usize, &'a [u8])>>,
    f: &mut FileDiff,
) -> Result<()> {
    let (mut old, mut new) = (hunk.old_lines, hunk.new_lines);
    let short = format!("a hunk of {} ends before its lines do", printable(&f.path));
    while old > 0 || new > 0 {
        let Some((n, raw)) = lines.next() else {
            bail!(short);
        };
        let (kind, rest) = match raw.split_first() {
            // `diff.suppressBlankEmpty` prints an empty context line without its space.
            None => (LineKind::Context, &[][..]),
            Some((b' ', rest)) => (LineKind::Context, rest),
            Some((b'+', rest)) => (LineKind::Added, rest),
            Some((b'-', rest)) => (LineKind::Deleted, rest),
            Some((b'\\', rest)) => (LineKind::NoNewline, rest),
            Some(_) => bail!("diff line {}: {short}", n + 1),
        };
        let left = match kind {
            LineKind::Context => old.checked_sub(1).zip(new.checked_sub(1)),
            LineKind::Added => Some(old).zip(new.checked_sub(1)),
            LineKind::Deleted => old.checked_sub(1).zip(Some(new)),
            LineKind::NoNewline => Some((old, new)),
        };
        let Some(left) = left else {
            bail!(
                "diff line {}: more lines than its hunk header counts",
                n + 1
            );
        };
        (old, new) = left;
        match kind {
            LineKind::Added => f.added += 1,
            LineKind::Deleted => f.deleted += 1,
            LineKind::Context | LineKind::NoNewline => {}
        }
        hunk.lines.push(line(kind, rest));
    }
    if let Some((_, raw)) = lines.next_if(|(_, raw)| raw.starts_with(b"\\")) {
        hunk.lines
            .push(line(LineKind::NoNewline, raw.get(1..).unwrap_or_default()));
    }
    Ok(())
}

fn line(kind: LineKind, raw: &[u8]) -> Line {
    let text = String::from_utf8_lossy(raw);
    let mut end = text.len().min(MAX_LINE_BYTES);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    Line {
        kind,
        text: text.get(..end).unwrap_or_default().to_owned(),
        cut: text.len() - end,
    }
}

/// What the owned-files check found (4.4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Owned {
    /// No assignment record, or one with no `owned` list: nothing is marked, and the output says
    /// so, since silence would read as "all inside".
    NotRecorded,
    Checked {
        /// Changed paths that match no owned entry. A rename counts under both its paths.
        outside: Vec<String>,
        /// Owned entries no change matched.
        untouched: Vec<String>,
    },
}

impl Owned {
    fn is_outside(&self, f: &FileDiff) -> bool {
        match self {
            Self::NotRecorded => false,
            Self::Checked { outside, .. } => f.paths().any(|p| outside.iter().any(|o| o == p)),
        }
    }
}

/// Checks every changed path against `owned`: paths (`src/x.rs`), folders (`src/github/` or
/// `src/github`) and globs (`tests/*.rs`, `src/**/mod.rs`; `*` and `?` stay inside one folder).
pub fn check_owned<'a>(owned: &[String], files: impl IntoIterator<Item = &'a FileDiff>) -> Owned {
    if owned.is_empty() {
        return Owned::NotRecorded;
    }
    let changed: BTreeSet<&str> = files.into_iter().flat_map(FileDiff::paths).collect();
    let outside = changed
        .iter()
        .filter(|p| !owned.iter().any(|o| owns(o, p)))
        .map(|p| (*p).to_owned())
        .collect();
    let untouched = owned
        .iter()
        .filter(|o| !changed.iter().any(|p| owns(o, p)))
        .cloned()
        .collect();
    Owned::Checked { outside, untouched }
}

fn owns(entry: &str, path: &str) -> bool {
    let entry = entry.strip_prefix("./").unwrap_or(entry);
    if entry.contains(['*', '?']) {
        let pat: Vec<&str> = entry.trim_end_matches('/').split('/').collect();
        let segs: Vec<&str> = path.split('/').collect();
        return glob_segments(&pat, &segs);
    }
    let dir = entry.trim_end_matches('/');
    path == entry
        || path
            .strip_prefix(dir)
            .is_some_and(|rest| rest.starts_with('/'))
}

fn glob_segments(pat: &[&str], segs: &[&str]) -> bool {
    match (pat.split_first(), segs.split_first()) {
        (None, None) => true,
        (Some((&"**", rest)), _) => {
            glob_segments(rest, segs)
                || segs
                    .split_first()
                    .is_some_and(|(_, s)| glob_segments(pat, s))
        }
        (Some((p, prest)), Some((s, srest))) => {
            glob_one(p.as_bytes(), s.as_bytes()) && glob_segments(prest, srest)
        }
        _ => false,
    }
}

/// `*` and `?` within one path segment.
fn glob_one(pat: &[u8], s: &[u8]) -> bool {
    match pat.split_first() {
        None => s.is_empty(),
        Some((b'*', rest)) => (0..=s.len()).any(|i| s.get(i..).is_some_and(|t| glob_one(rest, t))),
        Some((b'?', rest)) => s.split_first().is_some_and(|(_, t)| glob_one(rest, t)),
        Some((c, rest)) => s
            .split_first()
            .is_some_and(|(d, t)| c == d && glob_one(rest, t)),
    }
}

/// Where a diff came from, with the SHAs it compared, so a later look can pin the same range.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Source {
    Agent {
        agent: String,
        branch: String,
        base_ref: String,
        base: String,
        head: String,
    },
    Pr {
        number: u64,
        base: String,
        head: String,
        /// The head is in another repository: code nobody vetted (7.4).
        fork: bool,
    },
}

/// A diff to review: the committed range and, for an agent, its uncommitted changes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Review {
    pub source: Source,
    pub files: Vec<FileDiff>,
    /// `git diff HEAD` in the agent's worktree; always empty for a PR.
    pub uncommitted: Vec<FileDiff>,
    /// Only when the check was asked for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owned: Option<Owned>,
}

/// The agent's branch tip against the base its assignment recorded, three-dot, in its worktree.
pub fn agent(state_dir: &Path, agent: &str, check: bool) -> Result<Review> {
    let all = Assignments::load(&Assignments::path(state_dir))?;
    let Some(a) = all.get(agent) else {
        bail!(
            "{agent} has no assignment: `diff` compares an agent's branch with the base it was \
             assigned from. Use --pr for a pull request."
        );
    };
    check_sha(&a.base_sha).context("the assignment's base_sha")?;
    check_branch(&a.branch)?;
    if !a.worktree.is_dir() {
        bail!(
            "{agent}'s worktree {} is not a folder",
            printable(&a.worktree.display().to_string())
        );
    }
    let head = rev_parse(&a.worktree, &format!("refs/heads/{}", a.branch))
        .with_context(|| format!("finding {agent}'s branch {}", printable(&a.branch)))?;
    let files = parse(&git_diff(&a.worktree, &format!("{}...{head}", a.base_sha))?)?;
    let uncommitted = parse(&git_diff(&a.worktree, "HEAD")?)?;
    let owned = check.then(|| check_owned(&a.owned, files.iter().chain(&uncommitted)));
    Ok(Review {
        source: Source::Agent {
            agent: agent.to_owned(),
            branch: a.branch.clone(),
            base_ref: a.base_ref.clone(),
            base: a.base_sha.clone(),
            head,
        },
        files,
        uncommitted,
        owned,
    })
}

/// The fields of `gh pr view --json` that are used.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PrView {
    base_ref_oid: String,
    head_ref_oid: String,
    is_cross_repository: bool,
}

/// A PR: its head fetched into `refs/pitwall/pr/<n>` of the clone (no local branch), then
/// compared three-dot with the base gh reports. The PR has no assignment record, so the owned
/// check says so. `state_dir` is the workspace's, which gh runs under.
pub fn pr(
    config: &Config,
    state_dir: &Path,
    number: u64,
    check: bool,
) -> Result<(Review, Vec<String>)> {
    let cfg = github::require(config)?;
    let repo = repo::resolve(cfg)?;
    let gh = Gh::new(&cfg.gh, repo, state_dir)?;
    gh.ensure_ready()?;
    let n = number.to_string();
    let out = gh.read(&[
        "pr",
        "view",
        &n,
        "--json",
        "baseRefOid,headRefOid,isCrossRepository",
    ])?;
    let view: PrView = serde_json::from_str(&out.stdout)
        .with_context(|| format!("reading gh's answer about PR #{number}"))?;
    check_sha(&view.base_ref_oid).context("the PR's base commit")?;
    check_sha(&view.head_ref_oid).context("the PR's head commit")?;

    let clone = &cfg.clone;
    let local = format!("refs/pitwall/pr/{number}");
    // `+`: a PR head is force-pushed often, and this ref is pitwall's own.
    let spec = format!("+refs/pull/{number}/head:{local}");
    fetch(clone, &cfg.remote, &spec).with_context(|| format!("fetching PR #{number}"))?;
    if !has_commit(clone, &view.base_ref_oid)? {
        fetch(clone, &cfg.remote, &view.base_ref_oid)
            .with_context(|| format!("fetching PR #{number}'s base"))?;
    }
    let head = rev_parse(clone, &local)?;
    let mut notes = Vec::new();
    if head != view.head_ref_oid {
        notes.push(format!(
            "PR #{number} moved while it was read: gh said {}, the fetch got {}",
            short(&view.head_ref_oid),
            short(&head)
        ));
    }
    let files = parse(&git_diff(
        clone,
        &format!("{}...{head}", view.base_ref_oid),
    )?)?;
    let owned = check.then_some(Owned::NotRecorded);
    let review = Review {
        source: Source::Pr {
            number,
            base: view.base_ref_oid,
            head,
            fork: view.is_cross_repository,
        },
        files,
        uncommitted: Vec::new(),
        owned,
    };
    Ok((review, notes))
}

/// `--json` output. serde_json escapes C0 controls only; DEL, C1 and bidi controls can appear
/// only inside strings, so they become `\uXXXX` too: the same data for a parser, harmless on a
/// terminal.
pub fn to_json(r: &Review) -> Result<String> {
    let text = serde_json::to_string_pretty(r).context("writing the diff as JSON")?;
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if c.is_control() && c != '\n' || is_bidi(c) {
            out.push_str(&format!("\\u{:04x}", c as u32));
        } else {
            out.push(c);
        }
    }
    Ok(out)
}

/// `git diff` with every option that shapes its output given, so the repository's config (which
/// an agent can write) changes neither what the parser reads nor what runs: no external diff, no
/// textconv, no clean filter, no colour, standard prefixes, submodules as one line and never
/// entered to see whether they are dirty (that would run git, and its filters, inside them).
fn git_diff(dir: &Path, range: &str) -> Result<Vec<u8>> {
    git_with(
        dir,
        &no_filters(dir)?,
        &[
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "--no-relative",
            "--find-renames",
            "--submodule=short",
            "--ignore-submodules=dirty",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            "--end-of-options",
            range,
            "--",
        ],
    )
}

/// Text from a diff made safe for a terminal: C0 controls (tab kept), DEL and C1 become visible
/// symbols, and bidi controls are named, since they reorder what a reviewer sees (Trojan Source).
pub fn printable(s: &str) -> Cow<'_, str> {
    let bad = |c: char| (c.is_control() && c != '\t') || is_bidi(c);
    if !s.contains(bad) {
        return Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        match c {
            '\t' => out.push(c),
            '\0'..='\x1f' => out.push(char::from_u32(0x2400 + c as u32).unwrap_or('\u{fffd}')),
            '\x7f' => out.push('\u{2421}'),
            c if c.is_control() => out.push('\u{fffd}'),
            c if is_bidi(c) => out.push_str(&format!("<U+{:04X}>", c as u32)),
            c => out.push(c),
        }
    }
    Cow::Owned(out)
}

fn is_bidi(c: char) -> bool {
    matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{200e}' | '\u{200f}' | '\u{61c}')
}

/// The text form: a header, one line per file (`!` before a file outside the owned set), the
/// owned summary, then unless `stat` the hunks.
pub fn render(r: &Review, stat: bool) -> String {
    let mut out = String::new();
    let mut header = match &r.source {
        Source::Agent {
            agent,
            branch,
            base_ref,
            base,
            ..
        } => format!(
            "{} · {} vs {}@{}",
            printable(agent),
            printable(branch),
            printable(base_ref),
            short(base)
        ),
        Source::Pr {
            number,
            base,
            head,
            fork,
        } => {
            let fork = if *fork { " (fork)" } else { "" };
            format!("PR #{number}{fork} · {}...{}", short(base), short(head))
        }
    };
    header.push_str(&format!(" · {}", totals(&r.files)));
    match &r.owned {
        Some(Owned::NotRecorded) => header.push_str(" · no owned files recorded"),
        Some(Owned::Checked { outside, .. }) => {
            header.push_str(&format!(" · {} outside owned", outside.len()));
        }
        None => {}
    }
    out.push_str(&header);
    out.push('\n');
    list(&mut out, &r.files, r.owned.as_ref());
    if !r.uncommitted.is_empty() {
        out.push_str(&format!("uncommitted ({})\n", totals(&r.uncommitted)));
        list(&mut out, &r.uncommitted, r.owned.as_ref());
    }
    if let Some(Owned::Checked { outside, untouched }) = &r.owned {
        for (what, paths) in [("outside owned", outside), ("owned, untouched", untouched)] {
            if !paths.is_empty() {
                let paths: Vec<_> = paths.iter().map(|p| printable(p)).collect();
                out.push_str(&format!("{what}: {}\n", paths.join(", ")));
            }
        }
    }
    if !stat {
        for f in r.files.iter().chain(&r.uncommitted) {
            hunks(&mut out, f);
        }
    }
    out
}

fn totals(files: &[FileDiff]) -> String {
    let (add, del) = files
        .iter()
        .fold((0, 0), |(a, d), f| (a + f.added, d + f.deleted));
    let s = if files.len() == 1 { "" } else { "s" };
    format!("{} file{s} +{add} −{del}", files.len())
}

fn list(out: &mut String, files: &[FileDiff], owned: Option<&Owned>) {
    for f in files {
        let mark = if owned.is_some_and(|o| o.is_outside(f)) {
            '!'
        } else {
            ' '
        };
        let name = match &f.old_path {
            Some(old) => format!("{} → {}", printable(old), printable(&f.path)),
            None => printable(&f.path).into_owned(),
        };
        let counts = if f.binary {
            "binary".to_owned()
        } else {
            format!("+{} −{}", f.added, f.deleted)
        };
        out.push_str(&format!("{mark}{} {name}  {counts}", f.status.letter()));
        if let (Some(old), Some(new)) = (&f.old_mode, &f.new_mode) {
            out.push_str(&format!("  mode {} → {}", printable(old), printable(new)));
        }
        out.push('\n');
    }
}

fn hunks(out: &mut String, f: &FileDiff) {
    if f.hunks.is_empty() && !f.binary {
        return;
    }
    out.push_str(&format!(
        "\n── {} {}\n",
        f.status.letter(),
        printable(&f.path)
    ));
    if f.binary {
        out.push_str("(binary)\n");
        return;
    }
    if f.collapsed() {
        out.push_str(&format!(
            "(collapsed: {} lines of diff; --json has them all)\n",
            f.diff_lines()
        ));
        return;
    }
    for h in &f.hunks {
        // As git writes it: a count of 1 is left out.
        let range = |start: u64, n: u64| match n {
            1 => start.to_string(),
            n => format!("{start},{n}"),
        };
        out.push_str(&format!(
            "@@ -{} +{} @@",
            range(h.old_start, h.old_lines),
            range(h.new_start, h.new_lines)
        ));
        if !h.section.is_empty() {
            out.push(' ');
            out.push_str(&printable(&h.section));
        }
        out.push('\n');
        for l in &h.lines {
            let sign = match l.kind {
                LineKind::Context => ' ',
                LineKind::Added => '+',
                LineKind::Deleted => '-',
                LineKind::NoNewline => '\\',
            };
            out.push(sign);
            out.push_str(&printable(&l.text));
            if l.cut > 0 {
                out.push_str(&format!(" … ({} bytes cut)", l.cut));
            }
            out.push('\n');
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::process::Command;

    use super::*;
    use crate::assignments::Assignment;
    use crate::github::git::{check_fetch_config, runs_program_on_fetch};
    use crate::github::repo::Repo;

    fn one(text: &str) -> FileDiff {
        let mut files = parse(text.as_bytes()).unwrap();
        assert_eq!(files.len(), 1, "{files:#?}");
        files.remove(0)
    }

    fn kinds(f: &FileDiff) -> Vec<(LineKind, &str)> {
        f.hunks
            .iter()
            .flat_map(|h| &h.lines)
            .map(|l| (l.kind, l.text.as_str()))
            .collect()
    }

    #[test]
    fn an_empty_diff_has_no_files() {
        assert_eq!(parse(b"").unwrap(), []);
    }

    #[test]
    fn a_modified_file_with_function_context() {
        let f = one("diff --git a/src/poll.rs b/src/poll.rs\n\
             index 3f2a1c9..a81d0e2 100644\n\
             --- a/src/poll.rs\n\
             +++ b/src/poll.rs\n\
             @@ -180,3 +180,4 @@ pub fn watch(\n \
             let a = 1;\n\
             -let b = 2;\n\
             +let b = 3;\n\
             +let c = 4;\n \
             let d = 5;\n");
        assert_eq!(f.path, "src/poll.rs");
        assert_eq!(
            (f.status, f.added, f.deleted, f.binary),
            (Status::Modified, 2, 1, false)
        );
        let h = &f.hunks[0];
        assert_eq!(
            (h.old_start, h.old_lines, h.new_start, h.new_lines),
            (180, 3, 180, 4)
        );
        assert_eq!(h.section, "pub fn watch(");
        assert_eq!(
            kinds(&f),
            [
                (LineKind::Context, "let a = 1;"),
                (LineKind::Deleted, "let b = 2;"),
                (LineKind::Added, "let b = 3;"),
                (LineKind::Added, "let c = 4;"),
                (LineKind::Context, "let d = 5;"),
            ]
        );
    }

    #[test]
    fn added_deleted_and_counts_left_out() {
        let files = parse(
            b"diff --git a/new.rs b/new.rs\n\
              new file mode 100644\n\
              index 0000000..e69de29\n\
              --- /dev/null\n\
              +++ b/new.rs\n\
              @@ -0,0 +1 @@\n\
              +fn main() {}\n\
              diff --git a/old.rs b/old.rs\n\
              deleted file mode 100755\n\
              index e69de29..0000000\n\
              --- a/old.rs\n\
              +++ /dev/null\n\
              @@ -1,2 +0,0 @@\n\
              -a\n\
              -b\n",
        )
        .unwrap();
        assert_eq!(files.len(), 2);
        let (new, old) = (&files[0], &files[1]);
        assert_eq!(
            (new.path.as_str(), new.status, new.added),
            ("new.rs", Status::Added, 1)
        );
        assert_eq!(new.new_mode.as_deref(), Some("100644"));
        assert_eq!(
            (old.path.as_str(), old.status, old.deleted),
            ("old.rs", Status::Deleted, 2)
        );
        assert_eq!(old.old_mode.as_deref(), Some("100755"));
        assert_eq!((new.hunks[0].new_start, new.hunks[0].new_lines), (1, 1));
    }

    #[test]
    fn renames_copies_binaries_and_mode_changes() {
        let files = parse(
            b"diff --git a/a b/c d b/e f\n\
              similarity index 90%\n\
              rename from a b/c d\n\
              rename to e f\n\
              --- a/a b/c d\t\n\
              +++ b/e f\t\n\
              @@ -1 +1 @@\n\
              -x\n\
              +y\n\
              diff --git a/x.rs b/y.rs\n\
              similarity index 100%\n\
              copy from x.rs\n\
              copy to y.rs\n\
              diff --git a/logo.png b/logo.png\n\
              index 1111111..2222222 100644\n\
              Binary files a/logo.png and b/logo.png differ\n\
              diff --git a/run.sh b/run.sh\n\
              old mode 100644\n\
              new mode 100755\n",
        )
        .unwrap();
        let summary: Vec<_> = files
            .iter()
            .map(|f| (f.status, f.old_path.as_deref(), f.path.as_str(), f.binary))
            .collect();
        assert_eq!(
            summary,
            [
                (Status::Renamed, Some("a b/c d"), "e f", false),
                (Status::Copied, Some("x.rs"), "y.rs", false),
                (Status::Modified, None, "logo.png", true),
                (Status::Modified, None, "run.sh", false),
            ]
        );
        assert_eq!(files[3].old_mode.as_deref(), Some("100644"));
        assert_eq!(files[3].new_mode.as_deref(), Some("100755"));
    }

    #[test]
    fn no_newline_at_end_inside_and_after_a_hunk() {
        let f = one("diff --git a/f b/f\n\
             --- a/f\n\
             +++ b/f\n\
             @@ -1 +1 @@\n\
             -old\n\
             \\ No newline at end of file\n\
             +new\n\
             \\ No newline at end of file\n");
        assert_eq!(
            kinds(&f),
            [
                (LineKind::Deleted, "old"),
                (LineKind::NoNewline, " No newline at end of file"),
                (LineKind::Added, "new"),
                (LineKind::NoNewline, " No newline at end of file"),
            ]
        );
        assert_eq!((f.added, f.deleted), (1, 1));
    }

    #[test]
    fn content_that_looks_like_headers_stays_content() {
        // A removed `-- x`, an added `++ y` and an added `diff --git` line are counted by the
        // hunk header, never read as the start of another file.
        let f = one("diff --git a/f b/f\n\
             --- a/f\n\
             +++ b/f\n\
             @@ -1,2 +1,4 @@\n\
             --- a/evil\n\
             ++++ b/evil\n\
             +diff --git a/evil b/evil\n\
             +@@ -1 +1 @@\n \
             kept\n");
        assert_eq!(f.path, "f");
        assert_eq!(
            kinds(&f),
            [
                (LineKind::Deleted, "-- a/evil"),
                (LineKind::Added, "+++ b/evil"),
                (LineKind::Added, "diff --git a/evil b/evil"),
                (LineKind::Added, "@@ -1 +1 @@"),
                (LineKind::Context, "kept"),
            ]
        );
    }

    #[test]
    fn an_empty_context_line_without_its_space_is_context() {
        let f = one("diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -1,2 +1,2 @@\n\n-a\n+b\n");
        assert_eq!(kinds(&f)[0], (LineKind::Context, ""));
    }

    #[test]
    fn quoted_paths_keep_git_quoting() {
        let f = one("diff --git \"a/x\\ty\" \"b/x\\ty\"\nold mode 100644\nnew mode 100755\n");
        assert_eq!(f.path, "\"x\\ty\"");
        let f = one(
            "diff --git \"a/q\\\"\" \"b/q\\\"\"\n--- \"a/q\\\"\"\n+++ \"b/q\\\"\"\n@@ -1 +1 @@\n-a\n+b\n",
        );
        assert_eq!(f.path, "\"q\\\"\"");
    }

    #[test]
    fn malformed_diffs_are_errors() {
        for (text, want) in [
            ("+orphan\n", "before any file header"),
            (
                "diff --git a/f b/f\n@@ -1,2 +1,2 @@\n a\n",
                "ends before its lines do",
            ),
            (
                "diff --git a/f b/f\n@@ -1 +1 @@\n-a\n-b\n",
                "more lines than",
            ),
            (
                "diff --git a/f b/f\n@@ -1 +1 @@\n*a\n+b\n",
                "ends before its lines do",
            ),
            ("diff --git a/f b/f\n@@ -x +1 @@\n", "is not a hunk header"),
            (
                "diff --git a/f b/g h\nsimilarity index 50%\n",
                "has no path",
            ),
        ] {
            let e = format!("{:#}", parse(text.as_bytes()).unwrap_err());
            assert!(e.contains(want), "{text:?}: {e}");
        }
    }

    #[test]
    fn a_long_line_is_cut_at_a_char_boundary() {
        let long = "é".repeat(MAX_LINE_BYTES);
        let f = one(&format!(
            "diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -0,0 +1 @@\n+{long}\n"
        ));
        let l = &f.hunks[0].lines[0];
        assert_eq!(l.text.len(), MAX_LINE_BYTES);
        assert_eq!(l.cut, long.len() - MAX_LINE_BYTES);
    }

    #[test]
    fn hostile_text_is_printable() {
        for (s, want) in [
            ("plain\ttab", "plain\ttab"),
            ("\x1b[201~x", "\u{241b}[201~x"),
            ("a\rb\0", "a\u{240d}b\u{2400}"),
            ("c1 \u{9b}31m", "c1 \u{fffd}31m"),
            ("del \x7f", "del \u{2421}"),
            ("if admin\u{202e}\u{2066}", "if admin<U+202E><U+2066>"),
        ] {
            assert_eq!(printable(s), want, "{s:?}");
        }
        assert!(matches!(printable("ok"), Cow::Borrowed(_)));
    }

    fn file(path: &str, old: Option<&str>) -> FileDiff {
        FileDiff {
            path: path.into(),
            old_path: old.map(Into::into),
            ..FileDiff::new()
        }
    }

    fn owned(entries: &[&str], files: &[FileDiff]) -> Owned {
        let entries: Vec<String> = entries.iter().map(|e| (*e).to_owned()).collect();
        check_owned(&entries, files)
    }

    #[test]
    fn owned_paths_folders_and_globs() {
        let files = [
            file("docs/design/github.md", None),
            file("src/github/diff.rs", None),
            file("src/github/sub/mod.rs", None),
            file("tests/diff.rs", None),
            file("tests/common/mod.rs", None),
            file("src/githubx.rs", None),
            file("Cargo.toml", None),
        ];
        let got = owned(
            &[
                "docs/design/github.md",
                "src/github/",
                "tests/*.rs",
                "README.md",
            ],
            &files,
        );
        assert_eq!(
            got,
            Owned::Checked {
                outside: vec![
                    "Cargo.toml".into(),
                    "src/githubx.rs".into(),
                    "tests/common/mod.rs".into()
                ],
                untouched: vec!["README.md".into()],
            }
        );
        let Owned::Checked { outside, .. } = owned(&["src/github", "./tests/**/*.rs"], &files)
        else {
            panic!("checked");
        };
        assert_eq!(
            outside,
            ["Cargo.toml", "docs/design/github.md", "src/githubx.rs"]
        );
    }

    #[test]
    fn globs() {
        for (pat, path, want) in [
            ("tests/*.rs", "tests/a.rs", true),
            ("tests/*.rs", "tests/a/b.rs", false),
            ("src/**/mod.rs", "src/mod.rs", true),
            ("src/**/mod.rs", "src/a/b/mod.rs", true),
            ("src/**", "src/a/b.rs", true),
            ("src/?.rs", "src/a.rs", true),
            ("src/?.rs", "src/ab.rs", false),
            ("*", "a/b", false),
        ] {
            assert_eq!(owns(pat, path), want, "{pat} {path}");
        }
    }

    #[test]
    fn a_rename_counts_under_both_paths() {
        let files = [file("src/github/new.rs", Some("src/old.rs"))];
        let got = owned(&["src/github/", "src/other.rs"], &files);
        assert_eq!(
            got,
            Owned::Checked {
                outside: vec!["src/old.rs".into()],
                untouched: vec!["src/other.rs".into()],
            }
        );
        assert!(got.is_outside(&files[0]));
        let got = owned(&["src/old.rs"], &files);
        assert!(matches!(&got, Owned::Checked { outside, untouched }
            if outside == &["src/github/new.rs"] && untouched.is_empty()));
    }

    #[test]
    fn no_owned_list_says_so() {
        let files = [file("x", None)];
        assert_eq!(owned(&[], &files), Owned::NotRecorded);
        let r = Review {
            source: Source::Pr {
                number: 7,
                base: "a".repeat(40),
                head: "b".repeat(40),
                fork: true,
            },
            files: files.to_vec(),
            uncommitted: Vec::new(),
            owned: Some(Owned::NotRecorded),
        };
        let text = render(&r, true);
        assert_eq!(
            text,
            "PR #7 (fork) · aaaaaaa...bbbbbbb · 1 file +0 −0 · no owned files recorded\n M x  +0 −0\n"
        );
    }

    fn sh_git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    /// A repository whose `feat` branch adds, deletes, renames, changes a mode, a binary and a
    /// file losing its last newline, on top of `main`; and a config that would mangle diffs or
    /// run a program if the diff did not override it.
    fn repo() -> (tempfile::TempDir, PathBuf, String) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        fs::create_dir(&root).unwrap();
        sh_git(&root, &["init", "-q", "-b", "main"]);
        let w = |p: &str, c: &[u8]| fs::write(root.join(p), c).unwrap();
        w("keep.rs", b"fn a() {\n    1\n}\n");
        w("gone.rs", b"bye\n");
        w("moved.rs", b"one\ntwo\nthree\nfour\nfive\n");
        w("run.sh", b"echo\n");
        w("logo.png", b"\x89PNG\0\x01");
        w("tail.txt", b"end\n");
        sh_git(&root, &["add", "."]);
        sh_git(&root, &["commit", "-qm", "base"]);
        let base = sh_git(&root, &["rev-parse", "HEAD"]);
        sh_git(&root, &["checkout", "-qb", "feat"]);
        w("keep.rs", b"fn a() {\n    2\n}\n");
        fs::remove_file(root.join("gone.rs")).unwrap();
        fs::rename(root.join("moved.rs"), root.join("renamed.rs")).unwrap();
        fs::set_permissions(root.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
        w("logo.png", b"\x89PNG\0\x02");
        w("tail.txt", b"end");
        w("new.rs", b"\x1b]0;owned\x07\n");
        sh_git(&root, &["add", "-A"]);
        sh_git(&root, &["commit", "-qm", "change"]);
        let marker = dir.path().join("ran");
        let evil = format!("touch {}", marker.display());
        for (k, v) in [
            ("diff.noprefix", "true"),
            ("diff.mnemonicPrefix", "true"),
            ("diff.external", evil.as_str()),
            ("diff.suppressBlankEmpty", "true"),
            ("color.ui", "always"),
            ("core.pager", evil.as_str()),
        ] {
            sh_git(&root, &["config", k, v]);
        }
        fs::write(
            root.join(".gitattributes"),
            "*.rs diff=evil\n* filter=evil\n",
        )
        .unwrap();
        sh_git(&root, &["config", "diff.evil.textconv", &evil]);
        sh_git(
            &root,
            &["config", "filter.evil.clean", &format!("{evil}; cat")],
        );
        sh_git(&root, &["config", "filter.evil.process", &evil]);
        sh_git(&root, &["config", "filter.evil.required", "true"]);
        (dir, root, base)
    }

    #[test]
    fn a_real_git_diff_parses_whatever_the_repo_config_says() {
        let (dir, root, base) = repo();
        let files = parse(&git_diff(&root, &format!("{base}...feat")).unwrap()).unwrap();
        assert!(
            !dir.path().join("ran").exists(),
            "the repo's config ran a program"
        );
        let summary: Vec<_> = files
            .iter()
            .map(|f| (f.status, f.old_path.as_deref(), f.path.as_str(), f.binary))
            .collect();
        assert_eq!(
            summary,
            [
                (Status::Deleted, None, "gone.rs", false),
                (Status::Modified, None, "keep.rs", false),
                (Status::Modified, None, "logo.png", true),
                (Status::Added, None, "new.rs", false),
                (Status::Renamed, Some("moved.rs"), "renamed.rs", false),
                (Status::Modified, None, "run.sh", false),
                (Status::Modified, None, "tail.txt", false),
            ]
        );
        let keep = &files[1];
        assert_eq!(keep.hunks[0].section, "");
        assert_eq!((keep.added, keep.deleted), (1, 1));
        assert_eq!(files[5].new_mode.as_deref(), Some("100755"));
        assert_eq!(
            kinds(&files[6]).last().map(|k| k.0),
            Some(LineKind::NoNewline)
        );
        // The escape is kept as data and shown harmless.
        assert_eq!(kinds(&files[3]), [(LineKind::Added, "\x1b]0;owned\x07")]);
        let text = render(
            &Review {
                source: Source::Agent {
                    agent: "E1".into(),
                    branch: "feat".into(),
                    base_ref: "origin/main".into(),
                    base: base.clone(),
                    head: base.clone(),
                },
                files,
                uncommitted: Vec::new(),
                owned: None,
            },
            false,
        );
        assert!(text.contains("+\u{241b}]0;owned\u{2407}\n"), "{text}");
        assert!(!text.contains('\x1b'), "{text}");
        assert!(text.contains("R moved.rs → renamed.rs  +0 −0"), "{text}");
        assert!(
            text.contains("M run.sh  +0 −0  mode 100644 → 100755"),
            "{text}"
        );
        assert!(text.contains("M logo.png  binary"), "{text}");
    }

    #[test]
    fn an_agent_diff_reads_its_record_and_shows_uncommitted_changes() {
        let (_dir, root, base) = repo();
        fs::write(root.join("keep.rs"), "dirty\n").unwrap();
        let state = tempfile::tempdir().unwrap();
        let record = Assignment {
            repo: Repo::parse("acme/widgets").unwrap(),
            issue: 42,
            title: "Retry".into(),
            branch: "feat".into(),
            base_ref: "origin/main".into(),
            base_sha: base.clone(),
            worktree: root.clone(),
            brief: "/home/x/brief.md".into(),
            owned: vec!["keep.rs".into(), "*.rs".into(), "docs/".into()],
            assigned_at: 1,
        };
        Assignments::update(&Assignments::path(state.path()), |a| a.add("E1", record)).unwrap();

        let r = agent(state.path(), "E1", true).unwrap();
        assert!(!_dir.path().join("ran").exists(), "a clean filter ran");
        let Source::Agent { head, base: b, .. } = &r.source else {
            panic!("agent")
        };
        assert_eq!((b, head), (&base, &sh_git(&root, &["rev-parse", "feat"])));
        assert_eq!(r.files.len(), 7);
        assert_eq!(
            r.uncommitted
                .iter()
                .map(|f| f.path.as_str())
                .collect::<Vec<_>>(),
            ["keep.rs"]
        );
        assert_eq!(
            r.owned,
            Some(Owned::Checked {
                outside: ["logo.png", "run.sh", "tail.txt"]
                    .map(String::from)
                    .to_vec(),
                untouched: vec!["docs/".into()],
            })
        );
        let text = render(&r, true);
        assert!(text.starts_with("E1 · feat vs origin/main@"), "{text}");
        assert!(
            text.contains("· 7 files +3 −3 · 3 outside owned\n"),
            "{text}"
        );
        assert!(text.contains("\n!M run.sh"), "{text}");
        assert!(
            text.contains("uncommitted (1 file +1 −3)\n M keep.rs"),
            "{text}"
        );
        assert!(!text.contains("@@"), "--stat shows no hunks: {text}");

        let e = agent(state.path(), "E2", false).unwrap_err().to_string();
        assert!(e.starts_with("E2 has no assignment"), "{e}");
    }

    #[test]
    fn a_hostile_record_never_reaches_git_as_an_option() {
        let state = tempfile::tempdir().unwrap();
        for (branch, sha, want) in [
            ("--upload-pack=x", "3f2a1c9", "is not a branch name"),
            ("feat", "--output=/tmp/x", "is not a commit id"),
        ] {
            let record = Assignment {
                repo: Repo::parse("acme/widgets").unwrap(),
                issue: 1,
                title: "t".into(),
                branch: branch.into(),
                base_ref: "origin/main".into(),
                base_sha: sha.into(),
                worktree: state.path().into(),
                brief: "/home/x/b.md".into(),
                owned: Vec::new(),
                assigned_at: 1,
            };
            Assignments::update(&Assignments::path(state.path()), |a| a.add("E1", record)).unwrap();
            let e = format!("{:#}", agent(state.path(), "E1", false).unwrap_err());
            assert!(e.contains(want), "{e}");
        }
    }

    #[test]
    fn a_fetch_is_refused_when_the_clone_config_would_run_a_program() {
        let (_dir, root, _) = repo();
        // The filter and diff drivers `repo()` sets do not run on fetch.
        check_fetch_config(&root).unwrap();
        fs::write(root.join("inc"), "[core]\n\tsshCommand = x\n").unwrap();
        sh_git(&root, &["config", "include.path", "../inc"]);
        sh_git(&root, &["config", "remote.origin.uploadpack", "x"]);
        let e = check_fetch_config(&root).unwrap_err().to_string();
        assert!(
            e.contains("sets core.sshcommand, remote.origin.uploadpack in its own config"),
            "{e}"
        );
        for (key, runs) in [
            ("url.https://x/.insteadof", true),
            ("url.x.pushinsteadof", true),
            ("credential.https://x.helper", true),
            ("protocol.ext.allow", true),
            ("remote.origin.vcs", true),
            ("core.askpass", true),
            ("core.alternaterefscommand", true),
            ("remote.origin.url", false),
            ("core.filemode", false),
            ("credential.username", false),
        ] {
            assert_eq!(runs_program_on_fetch(key), runs, "{key}");
        }
    }

    #[test]
    fn a_filter_whose_name_is_not_utf8_is_still_turned_off() {
        let (dir, root, _) = repo();
        let marker = dir.path().join("ran-latin1");
        // A config file is bytes: write a driver named "\xe9vil" (Latin-1) by hand.
        let mut config = fs::read(root.join(".git/config")).unwrap();
        config.extend_from_slice(b"[filter \"\xe9vil\"]\n\tclean = touch ");
        config.extend_from_slice(marker.to_str().unwrap().as_bytes());
        config.extend_from_slice(b"; cat\n\trequired = true\n");
        fs::write(root.join(".git/config"), config).unwrap();
        let mut attrs = b"* filter=\xe9vil\n".to_vec();
        attrs.extend_from_slice(&fs::read(root.join(".gitattributes")).unwrap());
        fs::write(root.join(".gitattributes"), attrs).unwrap();
        fs::write(root.join("keep.rs"), "dirty\n").unwrap();
        let keys = no_filters(&root).unwrap();
        assert!(
            keys.iter()
                .any(|(k, _)| k.as_encoded_bytes() == b"filter.\xe9vil.clean")
        );
        parse(&git_diff(&root, "HEAD").unwrap()).unwrap();
        assert!(!marker.exists(), "the Latin-1 filter ran");
    }

    #[test]
    fn json_escapes_what_serde_json_leaves_raw() {
        let mut f = file("a\u{9b}b\u{202e}", None);
        f.hunks.push(Hunk {
            old_start: 1,
            old_lines: 0,
            new_start: 1,
            new_lines: 1,
            section: String::new(),
            lines: vec![line(LineKind::Added, "\x1b[31m\x7f".as_bytes())],
        });
        let r = Review {
            source: Source::Pr {
                number: 1,
                base: "a".repeat(40),
                head: "b".repeat(40),
                fork: false,
            },
            files: vec![f.clone()],
            uncommitted: Vec::new(),
            owned: None,
        };
        let text = to_json(&r).unwrap();
        assert!(
            !text
                .chars()
                .any(|c| (c.is_control() && c != '\n') || is_bidi(c)),
            "{text}"
        );
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v["files"][0]["path"], f.path.as_str());
        assert_eq!(
            v["files"][0]["hunks"][0]["lines"][0]["text"],
            "\x1b[31m\x7f"
        );
    }
}
