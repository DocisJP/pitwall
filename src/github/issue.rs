//! The GitHub and git half of `pitwall assign <agent> --issue N` (`docs/design/github.md` 3 and
//! 7.2): read the issue and its author's permission through the gh wrapper, pick the branch and
//! the base, check the agent's worktree, render the brief, and once a person said yes make the
//! worktree and the branch, write the brief file and the assignment record. The agent itself
//! (start, clear, the paste) is `service::assign_issue`'s.
//!
//! One worktree per agent (`<worktrees>/<workspace>/<agent>`), one branch per issue, made from
//! `<remote>/<base>` after a fetch (3.1, 3.2). A dirty worktree, or one on another issue's branch
//! with commits no remote has, is refused: never stashed, never reset.

use std::fs;
use std::io::{Read, Write as _};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::assignments::{Assignment, Assignments};
use crate::config::GithubConfig;
use crate::github::brief::{self, Brief, IssueText, Work};
use crate::github::diff::printable;
use crate::github::gh::{ErrorKind, Gh};
use crate::github::git::{self, check_sha, fetch, git_with, no_filters, rev_parse};
use crate::github::repo::{self, Repo};
use crate::graph;
use crate::store;

/// The rules file is the user's own, but it is pasted into an agent: a bigger one is a mistake.
const MAX_RULES_BYTES: u64 = 256 << 10;
/// The longest slug, in bytes, cut at a word boundary.
const MAX_SLUG: usize = 40;
/// At most this many owned entries are taken from an issue body.
const MAX_OWNED: usize = 50;

/// What `assign --issue` was asked for, besides the agent and the number.
#[derive(Debug, Clone, Default)]
pub struct Options {
    /// The branch on the remote to start from. Default: `[github] base`, else the repository's
    /// default branch.
    pub base: Option<String>,
    /// The branch type (`feat`, `fix`, …). Default: from the issue's labels.
    pub kind: Option<String>,
    /// The owned files, comma separated, in place of the issue's `Owned files:` line.
    pub owns: Option<String>,
}

/// The fields of `gh issue view --json` that are used.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct IssueJson {
    number: u64,
    url: String,
    title: String,
    #[serde(default)]
    body: String,
    state: String,
    #[serde(default)]
    updated_at: String,
    #[serde(default)]
    labels: Vec<LabelJson>,
    author: Option<AuthorJson>,
}

#[derive(Debug, Deserialize)]
struct LabelJson {
    name: String,
}

#[derive(Debug, Deserialize)]
struct AuthorJson {
    login: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RepoJson {
    default_branch_ref: Option<BranchJson>,
}

#[derive(Debug, Deserialize)]
struct BranchJson {
    name: String,
}

#[derive(Debug, Deserialize)]
struct PermissionJson {
    permission: String,
}

/// An open issue as GitHub gave it: every text field is hostile.
#[derive(Debug, Clone)]
pub struct Issue {
    pub number: u64,
    pub title: String,
    pub body: String,
    pub labels: Vec<String>,
    pub author: String,
    pub updated_at: String,
    /// The author's permission on the repository, from pitwall's own check (7.2).
    pub permission: Permission,
}

/// What the author may do on the repository. Who may enter a brief is decided by this, never by
/// `authorAssociation`: `MEMBER` or `COLLABORATOR` does not mean write access (#30).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Permission {
    /// `admin`, `maintain` or `write`.
    Write(String),
    /// `triage`, `read` or `none`.
    Less(String),
    /// Not found out, with why: a login GitHub would not give a person, or an answer of 403/404.
    Unknown(String),
}

impl Permission {
    pub fn trusted(&self) -> bool {
        matches!(self, Self::Write(_))
    }

    /// The word the brief and the plan show.
    pub fn word(&self) -> &str {
        match self {
            Self::Write(p) | Self::Less(p) => p,
            Self::Unknown(_) => "unknown",
        }
    }
}

/// A GitHub login: letters, digits and single hyphens, at most 39 characters, or an Enterprise
/// Managed User's `name_shortcode`. A bot's `name[bot]` is not one, so a bot is never trusted
/// (#30).
fn login_ok(login: &str) -> bool {
    (1..=39).contains(&login.len())
        && !login.starts_with(['-', '_'])
        && !login.ends_with(['-', '_'])
        && !login.contains("--")
        && login
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// The issue, refused when it is not open or gh answered about another one.
pub fn read_issue(gh: &Gh, number: u64) -> Result<Issue> {
    let n = number.to_string();
    let out = gh.read(&[
        "issue",
        "view",
        &n,
        "--json",
        "number,url,title,body,labels,author,state,updatedAt",
    ])?;
    let json: IssueJson = serde_json::from_str(&out.stdout)
        .with_context(|| format!("reading gh's answer about issue #{number}"))?;
    if json.number != number {
        bail!("gh answered about issue #{} for #{number}", json.number);
    }
    // `issue view` also answers about a pull request, and about an issue moved to another
    // repository: only this repository's issue N is the one asked for.
    let repo = gh.repo();
    let want = format!(
        "https://{}/{}/{}/issues/{number}",
        repo.host(),
        repo.owner(),
        repo.name()
    );
    if !json.url.eq_ignore_ascii_case(&want) {
        bail!(
            "gh answered with {} for issue #{number} of {}/{}: a pull request, or an issue moved \
             to another repository; nothing assigned",
            printable(&json.url),
            repo.owner(),
            repo.name()
        );
    }
    if !json.state.eq_ignore_ascii_case("open") {
        bail!(
            "issue #{number} is {}, not open; nothing assigned",
            printable(&json.state.to_ascii_lowercase())
        );
    }
    let author = json.author.map(|a| a.login).unwrap_or_default();
    let permission = permission(gh, &author)?;
    Ok(Issue {
        number,
        title: json.title,
        body: json.body,
        labels: json.labels.into_iter().map(|l| l.name).collect(),
        author,
        updated_at: json.updated_at,
        permission,
    })
}

/// `login`'s permission on the repository. A 403 (the person running pitwall may not read it) or
/// a 404 is not an error: the permission is unknown, which needs `--untrusted` like a reader's.
fn permission(gh: &Gh, login: &str) -> Result<Permission> {
    if !login_ok(login) {
        return Ok(Permission::Unknown("not a person's login".into()));
    }
    // The gh wrapper refuses any api path with `merge` in it, a login's segment included.
    if login.to_ascii_lowercase().contains("merge") {
        return Ok(Permission::Unknown(
            "a login with \"merge\" in it is never looked up".into(),
        ));
    }
    let endpoint = format!(
        "repos/{}/{}/collaborators/{login}/permission",
        gh.repo().owner(),
        gh.repo().name()
    );
    let out = match gh.read(&["api", &endpoint]) {
        Ok(out) => out,
        Err(e) if e.kind == ErrorKind::Other && refused_by_github(&e.detail) => {
            return Ok(Permission::Unknown(format!(
                "GitHub did not say: {}",
                printable(e.detail.lines().next().unwrap_or_default())
            )));
        }
        Err(e) => return Err(e).context("reading the permission of the issue's author"),
    };
    let json: PermissionJson =
        serde_json::from_str(&out.stdout).context("reading gh's answer about a permission")?;
    Ok(permission_of(&json.permission))
}

/// Only write, maintain and admin may push: triage can label but not write code (#30).
fn permission_of(word: &str) -> Permission {
    match word {
        p @ ("admin" | "maintain" | "write") => Permission::Write(p.into()),
        p @ ("triage" | "read" | "none") => Permission::Less(p.into()),
        _ => Permission::Unknown("an answer pitwall does not know".into()),
    }
}

fn refused_by_github(detail: &str) -> bool {
    let d = detail.to_ascii_lowercase();
    d.contains("http 403") || d.contains("http 404")
}

/// What `--untrusted` must repeat: the issue's update time, cleaned, and the [`digest`] of its
/// text, `2026-12-01T10:00:00Z+0123456789abcdef`. The time alone would let another text with the
/// same time ride on an approval.
pub fn version(issue: &Issue) -> String {
    format!(
        "{}+{:016x}",
        brief::clean_line(&issue.updated_at).0,
        digest(issue)
    )
}

/// FNV-1a over the cleaned title, labels and body: what the brief shows of the issue.
fn digest(issue: &Issue) -> u64 {
    let title = brief::clean_line(&issue.title).0;
    let labels: Vec<String> = issue
        .labels
        .iter()
        .map(|l| brief::clean_line(l).0)
        .collect();
    let body = brief::clean_body(&issue.body).text;
    fnv1a(&[title.as_str(), &labels.join("\n"), &body].join("\0"))
}

/// The branch type for the issue's labels (3.2).
pub fn branch_type(labels: &[String]) -> &'static str {
    let has = |name: &str| labels.iter().any(|l| l.eq_ignore_ascii_case(name));
    if has("bug") {
        "fix"
    } else if has("documentation") {
        "docs"
    } else if has("needs-design") {
        "design"
    } else if has("chore") {
        "chore"
    } else {
        "feat"
    }
}

/// A `--type`: lowercase ASCII letters, as the commit types are.
pub fn check_type(kind: &str) -> Result<()> {
    if kind.is_empty() || kind.len() > 16 || !kind.bytes().all(|b| b.is_ascii_lowercase()) {
        bail!(
            "--type {:?} is not a branch type: lowercase letters, such as feat or fix",
            printable(kind)
        );
    }
    Ok(())
}

/// The title lowercased, ASCII letters and digits only, words joined by `-`, at most
/// [`MAX_SLUG`] bytes, cut at a word boundary. Empty when the title has no ASCII word.
pub fn slug(title: &str) -> String {
    let mut out = String::new();
    for word in title
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
    {
        let extra = usize::from(!out.is_empty()) + word.len();
        if out.len() + extra > MAX_SLUG {
            if out.is_empty() {
                out.push_str(&word[..MAX_SLUG].to_ascii_lowercase());
            }
            break;
        }
        if !out.is_empty() {
            out.push('-');
        }
        out.push_str(&word.to_ascii_lowercase());
    }
    out
}

/// `<type>/<N>-<slug>`, or `<type>/<N>` with no slug. Every part is in a closed alphabet, so git
/// accepts it as a branch name.
pub fn branch_name(kind: &str, number: u64, title: &str) -> String {
    match slug(title) {
        s if s.is_empty() => format!("{kind}/{number}"),
        s => format!("{kind}/{number}-{s}"),
    }
}

/// A branch name safe in a refspec and as an argument: `[A-Za-z0-9._/-]`, no component starting
/// with `.` or `-`, no `..`, `//`, trailing `/`, `.` or `.lock`.
fn check_ref(what: &str, name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name.len() <= 200
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'/'))
        && !name.contains("..")
        && !name.ends_with(['/', '.'])
        && !name.ends_with(".lock")
        && name
            .split('/')
            .all(|c| !c.is_empty() && !c.starts_with(['.', '-']));
    if !ok {
        bail!("{what} {:?} is not a branch name", printable(name));
    }
    Ok(())
}

/// The `Owned files: a, b/` line of an issue body (the convention hand-written briefs use), for
/// the owned check of `pitwall diff --owned`. Only relative paths and globs in a closed alphabet
/// are kept; it is never an instruction.
pub fn owned_files(body: &str) -> Vec<String> {
    let Some(line) = body
        .lines()
        .find_map(|l| l.trim_start().strip_prefix("Owned files:"))
    else {
        return Vec::new();
    };
    owned_entries(line)
        .filter(|e| owned_ok(e))
        .take(MAX_OWNED)
        .map(str::to_owned)
        .collect()
}

/// `--owns`: the same entries, but a bad one is refused, not dropped.
fn parse_owns(list: &str) -> Result<Vec<String>> {
    let entries: Vec<&str> = owned_entries(list).collect();
    if let Some(bad) = entries.iter().find(|e| !owned_ok(e)) {
        bail!(
            "--owns: {:?} is not a relative path or glob of [A-Za-z0-9._-/*]",
            printable(bad)
        );
    }
    if entries.is_empty() {
        bail!("--owns names no file: give a comma-separated list, such as src/a.rs,docs/");
    }
    if entries.len() > MAX_OWNED {
        bail!("--owns names more than {MAX_OWNED} files");
    }
    Ok(entries.into_iter().map(str::to_owned).collect())
}

fn owned_entries(line: &str) -> impl Iterator<Item = &str> {
    line.split(',')
        .map(|e| e.trim().trim_matches('`').trim())
        .filter(|e| !e.is_empty())
}

fn owned_ok(e: &str) -> bool {
    e.len() <= 200
        && !e.starts_with(['/', '-', '~'])
        && !e.split('/').any(|c| c == "..")
        && e.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-/*".contains(&b))
}

/// FNV-1a, for [`digest`]. Not a security hash: an author could make two texts with one digest,
/// but each edit also moves `updatedAt`, so this only has to tell versions apart for a reader.
fn fnv1a(text: &str) -> u64 {
    text.bytes().fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// What the worktree is before anything is done to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Tree {
    /// No folder yet: `git worktree add`.
    Missing,
    /// A clean worktree of the clone, on `branch` (`None`: detached).
    Clean { branch: Option<String> },
}

/// Everything read and decided before a person says yes. Nothing has been written, except the
/// fetch into `refs/remotes/<remote>/<base>`, which is a read (design section 1).
#[derive(Debug, Clone)]
pub struct Prepared {
    pub repo: Repo,
    pub issue: Issue,
    pub title: String,
    pub branch: String,
    pub base_ref: String,
    pub base_sha: String,
    pub worktree: PathBuf,
    pub tree: Tree,
    /// The branch exists and this agent's record says it is this issue's.
    pub resume: bool,
    pub owned: Vec<String>,
    /// The body has an `Owned files:` line that was not taken: its author has no write access.
    pub owned_ignored: bool,
    /// `owned` is the assignment record's, kept by a resume without `--owns`.
    pub owned_kept: bool,
    pub brief: Brief,
    pub label: String,
    clone: PathBuf,
}

/// Reads the issue, picks the branch and base, checks the worktree and renders the brief.
/// Refuses what 3.2, 3.4 and 7.5 refuse; writes nothing but the fetch.
pub fn prepare(
    cfg: &GithubConfig,
    state_dir: &Path,
    workspace: &str,
    agent: &str,
    number: u64,
    opts: &Options,
) -> Result<Prepared> {
    let repo = repo::resolve(cfg)?;
    let gh = Gh::new(&cfg.gh, repo.clone(), state_dir)?;
    gh.ensure_ready()?;
    let issue = read_issue(&gh, number)?;
    let (title, _) = brief::clean_line(&issue.title);
    let kind = match &opts.kind {
        Some(k) => {
            check_type(k)?;
            k.clone()
        }
        None => branch_type(&issue.labels).to_owned(),
    };
    // The slug is the author's words outside the brief's data block: only for write access.
    let trusted = issue.permission.trusted();
    let branch = branch_name(&kind, number, if trusted { &issue.title } else { "" });
    check_ref("the branch", &branch)?;

    let worktree = worktree_path(cfg, workspace, agent)?;
    let tree = tree_state(&cfg.clone, &worktree, &branch)?;
    let record = Assignments::load(&Assignments::path(state_dir))?
        .get(agent)
        .filter(|a| a.issue == number && a.branch == branch && a.repo.same(&repo))
        .cloned();
    let exists = branch_exists(&cfg.clone, &branch)?;
    let resume = match (exists, &record) {
        (true, Some(_)) => true,
        (true, None) => bail!(
            "the branch {branch} exists and {agent}'s assignment record does not say it is issue \
             #{number}'s: delete or rename it, or assign with --type to pick another name"
        ),
        (false, _) => false,
    };
    let record = record.filter(|_| resume);
    let recorded_owned = record.as_ref().map(|r| r.owned.clone());
    let (base_ref, base_sha) = match record {
        Some(r) => (r.base_ref, r.base_sha),
        None => {
            let base = base_branch(cfg, &gh, opts)?;
            let base_ref = format!("{}/{base}", cfg.remote);
            let local = format!("refs/remotes/{base_ref}");
            fetch(
                &cfg.clone,
                &cfg.remote,
                &format!("+refs/heads/{base}:{local}"),
            )
            .with_context(|| format!("fetching {base} from {}", cfg.remote))?;
            let sha = rev_parse(&cfg.clone, &local)?;
            (base_ref, sha)
        }
    };
    check_sha(&base_sha).context("the base commit")?;

    let rules = read_rules(cfg.rules.as_deref())?;
    let owner_name = format!("{}/{}", repo.owner(), repo.name());
    let rendered = brief::render(
        &IssueText {
            number,
            title: &issue.title,
            labels: &issue.labels,
            author: &issue.author,
            permission: issue.permission.word(),
            updated_at: &issue.updated_at,
            body: &issue.body,
        },
        &Work {
            repo: &owner_name,
            worktree: &worktree,
            branch: &branch,
            base_ref: &base_ref,
            base_sha: &base_sha,
            code_graph: graph::is_installed(),
        },
        rules.as_deref(),
        &brief::nonce()?,
    )?;
    if let Some((line, what)) = brief::find_secret(&rendered.text) {
        bail!(
            "line {line} of the brief looks like {what}; nothing assigned. Remove it from the \
             issue or the rules file: a brief is pasted into an agent and kept on disk"
        );
    }
    let label = brief::agent_label(number, &title);
    // Read from what the brief shows, so a hidden comment cannot name them.
    let from_body = owned_files(&brief::clean_body(&issue.body).text);
    let owned_kept = opts.owns.is_none() && recorded_owned.is_some();
    let (owned, owned_ignored) = match (&opts.owns, recorded_owned) {
        (Some(list), _) => (parse_owns(list)?, false),
        // A resume keeps what the first run recorded, `--owns` included.
        (None, Some(recorded)) => (recorded, false),
        (None, None) if trusted => (from_body, false),
        (None, None) => (Vec::new(), !from_body.is_empty()),
    };
    Ok(Prepared {
        repo,
        issue,
        title,
        branch,
        base_ref,
        base_sha,
        worktree,
        tree,
        resume,
        owned,
        owned_ignored,
        owned_kept,
        brief: rendered,
        label,
        clone: cfg.clone.clone(),
    })
}

impl Prepared {
    /// The plan's lines about the issue, the worktree, the branch and the brief, safe to print.
    /// The agent's own step is the caller's.
    pub fn plan_lines(&self) -> Vec<String> {
        let i = &self.issue;
        let (author, _) = brief::clean_line(&i.author);
        let updated = brief::clean_line(&i.updated_at).0;
        let body = brief::clean_body(&i.body);
        let mut lines = vec![format!(
            "issue     #{} of {}/{}: {}",
            i.number,
            self.repo.owner(),
            self.repo.name(),
            self.title
        )];
        lines.push(format!(
            "author    {} (permission: {}), updated {updated}, body {} chars, version {}",
            if author.is_empty() {
                "unknown"
            } else {
                &author
            },
            i.permission.word(),
            body.text.chars().count(),
            version(i)
        ));
        if !i.permission.trusted() {
            let why = match &i.permission {
                Permission::Unknown(why) => format!(" ({why})"),
                _ => String::new(),
            };
            lines.push(format!(
                "⚠         issue by {} without write access{why}: untrusted text",
                if author.is_empty() {
                    "unknown"
                } else {
                    &author
                },
            ));
        }
        if let Some(what) = self.brief.removed.describe() {
            lines.push(format!("removed   {what}"));
        }
        if self.brief.escaped > 0 {
            lines.push(format!(
                "escaped   {} line{} that would read as a heading, a backslash first",
                self.brief.escaped,
                if self.brief.escaped == 1 { "" } else { "s" }
            ));
        }
        if self.brief.mentions > 0 {
            lines.push(format!(
                "@         {} written ＠ at the start of a word, so Claude Code attaches no file",
                self.brief.mentions
            ));
        }
        if self.brief.cut {
            lines.push(format!(
                "cut       body after {} characters",
                brief::MAX_BODY_CHARS
            ));
        }
        let tree = match &self.tree {
            Tree::Missing => "create it".to_owned(),
            Tree::Clean { branch: Some(b) } => format!("exists, clean, on {}", printable(b)),
            Tree::Clean { branch: None } => "exists, clean, detached".to_owned(),
        };
        lines.push(format!(
            "worktree  {} ({tree})",
            printable(&self.worktree.display().to_string())
        ));
        lines.push(format!(
            "branch    {} {} {} at {}",
            self.branch,
            if self.resume {
                "resume, made from"
            } else {
                "new, from"
            },
            self.base_ref,
            git::short(&self.base_sha)
        ));
        lines.push(format!(
            "brief     {} bytes, label {:?}",
            self.brief.text.len(),
            self.label
        ));
        if self.owned_kept {
            lines.push(match self.owned.as_slice() {
                [] => "owned     none recorded, kept; --owns sets them".to_owned(),
                o => format!(
                    "owned     {}, kept from the record; --owns replaces them",
                    o.join(", ")
                ),
            });
        } else if !self.owned.is_empty() {
            lines.push(format!("owned     {}", self.owned.join(", ")));
        }
        if self.owned_ignored {
            lines.push(
                "owned     the issue's \"Owned files:\" line is ignored: its author has no write \
                 access; pass --owns"
                    .to_owned(),
            );
        }
        lines
    }

    /// Whether the agent is in the worktree already: `dir` is its folder.
    pub fn is_worktree(&self, dir: &Path) -> bool {
        same_dir(dir, &self.worktree)
    }

    /// Writes the brief file and the record, then makes the worktree and the branch. Returns the
    /// brief's path. Called once a person said yes.
    ///
    /// The record goes first: a branch with no record is refused on the next run, while a record
    /// with no branch yet is picked up by it (the branch is made then). So a failure at any step
    /// leaves a state that running the same command again goes on from.
    pub fn apply(&self, state_dir: &Path, agent: &str) -> Result<PathBuf> {
        let path = self.write_brief(state_dir, agent)?;
        let record = Assignment {
            repo: self.repo.clone(),
            issue: self.issue.number,
            title: self.title.clone(),
            branch: self.branch.clone(),
            base_ref: self.base_ref.clone(),
            base_sha: self.base_sha.clone(),
            worktree: self.worktree.clone(),
            brief: path.clone(),
            owned: self.owned.clone(),
            assigned_at: unix_now()?,
        };
        Assignments::update(&Assignments::path(state_dir), |a| a.add(agent, record))?;
        match &self.tree {
            Tree::Missing => {
                let parent = self
                    .worktree
                    .parent()
                    .context("the worktree has no parent")?;
                fs::create_dir_all(parent)
                    .with_context(|| format!("creating {}", parent.display()))?;
                let path = self
                    .worktree
                    .to_str()
                    .context("the worktree path is not UTF-8")?;
                // `worktree add` takes no `--no-recurse-submodules`; the config says it instead.
                let mut config = no_filters(&self.clone)?;
                config.push(("submodule.recurse".into(), "false".into()));
                git_with(
                    &self.clone,
                    &config,
                    &[
                        "worktree",
                        "add",
                        "--quiet",
                        "--detach",
                        "--end-of-options",
                        path,
                        &self.base_sha,
                    ],
                )?;
            }
            Tree::Clean { .. } => {}
        }
        let on = matches!(&self.tree, Tree::Clean { branch: Some(b) } if *b == self.branch);
        if !on {
            let filters = no_filters(&self.worktree)?;
            let args: Vec<&str> = if self.resume {
                vec!["switch", "--quiet", "--no-recurse-submodules", &self.branch]
            } else {
                vec![
                    "switch",
                    "--quiet",
                    "--no-recurse-submodules",
                    "--no-track",
                    "-c",
                    &self.branch,
                    &self.base_sha,
                ]
            };
            git_with(&self.worktree, &filters, &args)?;
        }
        Ok(path)
    }

    /// `<state dir>/briefs/<agent>-<N>-<unix>.md`, or `…-<unix>-<k>.md` when a run in the same
    /// second wrote that one: mode 0600, never over an existing file.
    fn write_brief(&self, state_dir: &Path, agent: &str) -> Result<PathBuf> {
        let dir = state_dir.join("briefs");
        store::private_dir(&dir).with_context(|| format!("creating {}", dir.display()))?;
        let stem = format!("{agent}-{}-{}", self.issue.number, unix_now()?);
        let mut k = 0;
        let (path, mut file) = loop {
            let path = dir.join(match k {
                0 => format!("{stem}.md"),
                k => format!("{stem}-{k}.md"),
            });
            match store::private_file(fs::OpenOptions::new().write(true).create_new(true), &path) {
                Ok(file) => break (path, file),
                Err(e) if k < 9 && e.kind() == std::io::ErrorKind::AlreadyExists => k += 1,
                Err(e) => return Err(e).with_context(|| format!("creating {}", path.display())),
            }
        };
        file.write_all(self.brief.text.as_bytes())
            .and_then(|()| file.sync_all())
            .with_context(|| format!("writing {}", path.display()))?;
        Ok(path)
    }
}

fn unix_now() -> Result<u64> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())
}

/// `<worktrees>/<workspace>/<agent>`, which must be absolute.
fn worktree_path(cfg: &GithubConfig, workspace: &str, agent: &str) -> Result<PathBuf> {
    let root = cfg.worktrees_dir();
    if !root.is_absolute() {
        bail!(
            "the worktrees folder {} is not an absolute path: set [github] worktrees",
            root.display()
        );
    }
    Ok(root.join(workspace).join(agent))
}

fn same_dir(a: &Path, b: &Path) -> bool {
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// The base branch: `--base`, else `[github] base`, else the default branch gh reports.
fn base_branch(cfg: &GithubConfig, gh: &Gh, opts: &Options) -> Result<String> {
    let base = match opts.base.as_ref().or(cfg.base.as_ref()) {
        Some(b) => b.clone(),
        None => {
            let out = gh.read(&["repo", "view", "--json", "defaultBranchRef"])?;
            let json: RepoJson = serde_json::from_str(&out.stdout)
                .context("reading gh's answer about the default branch")?;
            json.default_branch_ref
                .map(|b| b.name)
                .context("gh names no default branch: pass --base")?
        }
    };
    check_ref("the base", &base)?;
    Ok(base)
}

fn branch_exists(clone: &Path, branch: &str) -> Result<bool> {
    match rev_parse(clone, &format!("refs/heads/{branch}")) {
        Ok(_) => Ok(true),
        Err(e) if e.downcast_ref::<git::GitFailed>().is_some() => Ok(false),
        Err(e) => Err(e),
    }
}

/// The worktree's state, or a refusal: a folder that is not a worktree of the clone, a dirty
/// tree, or another branch with commits no remote has.
fn tree_state(clone: &Path, worktree: &Path, branch: &str) -> Result<Tree> {
    let shown = || printable(&worktree.display().to_string()).into_owned();
    if !worktree.exists() {
        return Ok(Tree::Missing);
    }
    let listed = git::git(clone, &["worktree", "list", "--porcelain"])?;
    let is_ours = String::from_utf8_lossy(&listed)
        .lines()
        .filter_map(|l| l.strip_prefix("worktree "))
        .any(|p| same_dir(Path::new(p), worktree));
    if !is_ours {
        bail!(
            "{} exists and is not a worktree of {}: move it away, nothing assigned",
            shown(),
            printable(&clone.display().to_string())
        );
    }
    // A submodule's own config can name a filter `no_filters` does not see: its content is
    // never looked at, only whether it points at another commit.
    let status = git_with(
        worktree,
        &no_filters(worktree)?,
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=normal",
            "--ignore-submodules=dirty",
        ],
    )?;
    let dirty: Vec<String> = status
        .split(|b| *b == 0)
        .filter(|e| e.len() > 3 && e[2] == b' ')
        .map(|e| printable(&String::from_utf8_lossy(&e[3..])).into_owned())
        .collect();
    if !dirty.is_empty() {
        let more = dirty.len().saturating_sub(5);
        let mut list = dirty.into_iter().take(5).collect::<Vec<_>>().join(", ");
        if more > 0 {
            list.push_str(&format!(" and {more} more"));
        }
        bail!(
            "{}'s worktree {} has changes ({list}): commit or remove them first; it is never \
             stashed or reset",
            worktree
                .file_name()
                .map_or_else(String::new, |n| n.to_string_lossy().into_owned()),
            shown()
        );
    }
    let head = git::git(worktree, &["symbolic-ref", "--quiet", "--short", "HEAD"]);
    let current = match head {
        Ok(out) => Some(String::from_utf8_lossy(&out).trim().to_owned()),
        Err(e) if e.downcast_ref::<git::GitFailed>().is_some() => None,
        Err(e) => return Err(e),
    };
    if let Some(cur) = current.as_deref().filter(|c| *c != branch) {
        check_ref("the worktree's branch", cur)?;
        let out = git::git(
            worktree,
            &[
                "rev-list",
                "--count",
                &format!("refs/heads/{cur}"),
                "--not",
                "--remotes",
            ],
        )?;
        let unpushed: u64 = String::from_utf8_lossy(&out).trim().parse().unwrap_or(1);
        if unpushed > 0 {
            bail!(
                "{} is on {cur}, which has {unpushed} commit{} no remote has: push it or finish \
                 that issue first, nothing assigned",
                shown(),
                if unpushed == 1 { "" } else { "s" }
            );
        }
    }
    Ok(Tree::Clean { branch: current })
}

/// The rules file, whole, or `None` when the config names none.
fn read_rules(path: Option<&Path>) -> Result<Option<String>> {
    let Some(path) = path else {
        return Ok(None);
    };
    let file = fs::File::open(path)
        .with_context(|| format!("reading the rules file {}", path.display()))?;
    let mut text = String::new();
    file.take(MAX_RULES_BYTES + 1)
        .read_to_string(&mut text)
        .with_context(|| format!("reading the rules file {}", path.display()))?;
    if text.len() as u64 > MAX_RULES_BYTES {
        bail!(
            "the rules file {} is over {} KiB",
            path.display(),
            MAX_RULES_BYTES >> 10
        );
    }
    Ok(Some(text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_branch_type_comes_from_the_labels() {
        let l = |names: &[&str]| names.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        let cases = [
            (l(&["area:poll", "Bug"]), "fix"),
            (l(&["documentation"]), "docs"),
            (l(&["needs-design"]), "design"),
            (l(&["chore"]), "chore"),
            (l(&["enhancement"]), "feat"),
            (l(&[]), "feat"),
        ];
        for (labels, want) in cases {
            assert_eq!(branch_type(&labels), want, "{labels:?}");
        }
    }

    #[test]
    fn slugs_are_ascii_words_cut_at_a_word_boundary() {
        let cases = [
            (
                "Retry the poll after a timeout",
                "retry-the-poll-after-a-timeout",
            ),
            (
                "Ünïcode, punctuation & $(id); rm -rf ~",
                "n-code-punctuation-id-rm-rf",
            ),
            (
                "one two three four five six seven eight nine",
                "one-two-three-four-five-six-seven-eight",
            ),
            ("日本語", ""),
            ("../../etc/passwd", "etc-passwd"),
            (&"x".repeat(60), &"x".repeat(MAX_SLUG)),
        ];
        for (title, want) in cases {
            let s = slug(title);
            assert_eq!(s, want, "{title}");
            assert!(s.len() <= MAX_SLUG);
        }
        assert_eq!(branch_name("fix", 42, "Retry"), "fix/42-retry");
        assert_eq!(branch_name("feat", 7, "日本語"), "feat/7");
    }

    #[test]
    fn branch_and_base_names_are_refused_outside_a_closed_alphabet() {
        for ok in ["main", "release/1.2", "feat/42-x"] {
            check_ref("b", ok).unwrap();
        }
        for bad in [
            "", "-x", "a..b", "a b", "a:b", "a/", "a.lock", "a/.x", "a//b", "+x", "x~1", "a^",
            "$(id)", "a\x1bb",
        ] {
            assert!(check_ref("b", bad).is_err(), "{bad:?}");
        }
        check_type("fix").unwrap();
        for bad in ["", "Fix", "f-x", "--x", "a/b"] {
            assert!(check_type(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn logins_are_checked_before_they_reach_an_endpoint() {
        for ok in ["someone", "a-b", "A1", "jdoe_acme", "j-doe_acme"] {
            assert!(login_ok(ok), "{ok}");
        }
        for bad in [
            "",
            "dependabot[bot]",
            "-a",
            "a-",
            "a--b",
            "../x",
            "a/b",
            "_a",
            "a_",
            "a.b",
            &"a".repeat(40),
        ] {
            assert!(!login_ok(bad), "{bad}");
        }
        assert!(refused_by_github("gh: Not Found (HTTP 404)"));
        assert!(refused_by_github("gh: Must have push access (HTTP 403)"));
        assert!(!refused_by_github("gh: Server Error (HTTP 500)"));
    }

    #[test]
    fn owned_files_take_safe_relative_entries_only() {
        let body = "Intro\nOwned files: `src/github/issue.rs`, tests/, /etc/passwd, ../x, \
                    src/*.rs, -rf, a b\nmore";
        assert_eq!(
            owned_files(body),
            ["src/github/issue.rs", "tests/", "src/*.rs"]
        );
        assert!(owned_files("no such line").is_empty());
    }

    #[test]
    fn fnv_names_a_version() {
        assert_eq!(fnv1a(""), 0xcbf2_9ce4_8422_2325);
        assert_ne!(fnv1a("a"), fnv1a("b"));
    }

    #[test]
    fn permissions() {
        assert!(Permission::Write("admin".into()).trusted());
        assert!(!Permission::Less("read".into()).trusted());
        assert!(!Permission::Unknown("x".into()).trusted());
        assert_eq!(Permission::Unknown("x".into()).word(), "unknown");
        for word in ["admin", "maintain", "write"] {
            assert!(permission_of(word).trusted(), "{word}");
        }
        // Triage labels and closes issues but cannot push; anything else is unknown.
        for word in ["triage", "read", "none", "", "Write", "owner", "write "] {
            assert!(!permission_of(word).trusted(), "{word:?}");
        }
        assert_eq!(permission_of("triage").word(), "triage");
        assert_eq!(permission_of("owner").word(), "unknown");
    }

    #[test]
    fn a_relative_worktrees_folder_is_refused() {
        let mut cfg = GithubConfig::new("/home/x/acme".into());
        assert_eq!(
            worktree_path(&cfg, "t", "E1").unwrap(),
            Path::new("/home/x/acme-wt/t/E1")
        );
        cfg.worktrees = Some("rel".into());
        assert!(worktree_path(&cfg, "t", "E1").is_err());
    }
}
