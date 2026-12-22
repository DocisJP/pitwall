//! The only place that runs `gh` (`docs/design/github.md` section 9). Reads pass an allowlist;
//! writes pass another and need a [`Confirmed`] for exactly that command. Merging is in neither
//! list, so no code path can reach it: a refused call fails before anything is spawned.
//!
//! An allowlist names the subcommand and every flag it may take. A selector is a number: a URL
//! or a branch name would let gh pick another repository or PR. [`Gh`] holds the repository and
//! adds `--repo` / `--hostname` itself, so callers never pass them and gh never falls back to
//! `GH_HOST` or `GH_REPO`. gh runs in an empty folder of pitwall's own, so it has no git
//! repository to fall back to either. Reads stay in the repository: no free-text search, `gh api`
//! only under `repos/OWNER/NAME`, and every item a list returns must link into it.

use std::fmt;
use std::fs;
use std::io::{self, Read};
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use serde::Deserialize;

pub use super::confirm::Confirmed;
use super::repo::Repo;

/// The oldest gh pitwall accepts. Every `--json` field and flag it uses is older than this.
pub const MIN_VERSION: (u32, u32, u32) = (2, 40, 0);

/// How long one gh call may run before it is killed.
pub const TIMEOUT: Duration = Duration::from_secs(120);
/// The most stdout one call may print; more is an error, never a cut answer.
pub const MAX_STDOUT: usize = 32 << 20;
/// gh's message is kept up to this size; the rest is read and dropped.
const MAX_STDERR: usize = 64 << 10;
/// The folder, inside the state folder, that gh runs in. It stays empty.
const GH_CWD: &str = "gh-cwd";

/// Text fixed in pitwall's source: a GraphQL query or a jq filter. Made by [`gh_literal!`] only,
/// whose `concat!` takes literals alone, so no text read at run time can become one. A
/// `&'static str` would not do: `Box::leak` makes one from anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Literal(&'static str);

impl Literal {
    /// For [`gh_literal!`] only: called directly, it would take any `&'static str`.
    #[doc(hidden)]
    pub const fn from_macro(text: &'static str) -> Self {
        Self(text)
    }

    pub const fn as_str(self) -> &'static str {
        self.0
    }
}

/// A [`Literal`] from a string literal: `gh_literal!(".[].number")`.
#[macro_export]
macro_rules! gh_literal {
    ($text:literal) => {
        $crate::github::gh::Literal::from_macro(concat!($text))
    };
}

/// How a `gh api` read filters its answer, with text fixed in the source. jq can read the
/// environment (`env`, `$ENV`), so a filter built at run time could print a token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Filter {
    Jq(Literal),
    Template(Literal),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    Read,
    Write,
}

impl fmt::Display for Access {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Read => "read",
            Self::Write => "write",
        })
    }
}

/// What gh printed for a call that exited 0.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Output {
    pub stdout: String,
    pub stderr: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    /// No gh at the configured name or path.
    NotFound,
    /// gh older than [`MIN_VERSION`], or a version line that does not parse.
    TooOld,
    NotLoggedIn,
    RateLimited,
    /// The token is not authorized for an organization's SAML single sign-on.
    Sso,
    Network,
    /// Not in the allowlist, or not the command a person confirmed: nothing was spawned.
    Refused,
    /// gh ran longer than [`TIMEOUT`] and was killed.
    Timeout,
    /// gh printed more than [`MAX_STDOUT`] and was killed.
    TooLarge,
    Other,
}

/// A failed gh call. gh's own message is always kept in `detail` and shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GhError {
    pub kind: ErrorKind,
    /// The first words of the command, for the message: `gh pr list`.
    pub command: String,
    pub host: String,
    /// gh's stderr, or the spawn error, trimmed.
    pub detail: String,
}

impl fmt::Display for GhError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let host = &self.host;
        match self.kind {
            ErrorKind::NotFound => write!(
                f,
                "GitHub features need the gh CLI: https://cli.github.com, \
                 then gh auth login --hostname {host}"
            )?,
            ErrorKind::TooOld => {
                let (a, b, c) = MIN_VERSION;
                write!(f, "pitwall needs gh {a}.{b}.{c} or newer: upgrade gh")?;
            }
            ErrorKind::NotLoggedIn => {
                write!(
                    f,
                    "gh is not logged in to {host}: run gh auth login --hostname {host}"
                )?;
                // Real hosts have a dot; a bare word is most likely an SSH alias from the remote.
                if !host.contains('.') {
                    write!(
                        f,
                        " (if {host} is an SSH alias, set repo = \"OWNER/NAME\" in [github])"
                    )?;
                }
            }
            ErrorKind::RateLimited => write!(f, "GitHub's rate limit is reached on {host}")?,
            // gh's message names the URL that authorizes the token: it is passed on unchanged.
            ErrorKind::Sso => return f.write_str(&self.detail),
            ErrorKind::Network => write!(f, "gh cannot reach {host}")?,
            ErrorKind::Refused => write!(f, "pitwall never runs `{}`", self.command)?,
            ErrorKind::Timeout => write!(f, "`{}` took too long and was stopped", self.command)?,
            ErrorKind::TooLarge => {
                write!(f, "`{}` printed too much and was stopped", self.command)?
            }
            ErrorKind::Other => write!(f, "`{}` failed", self.command)?,
        }
        if !self.detail.is_empty() {
            write!(f, ": {}", self.detail)?;
        }
        Ok(())
    }
}

impl std::error::Error for GhError {}

/// Classifies a failed call from its exit code and stderr. gh exits 4 when it needs a login.
pub fn classify(code: Option<i32>, stderr: &str) -> ErrorKind {
    let s = stderr.to_ascii_lowercase();
    let any = |needles: &[&str]| needles.iter().any(|n| s.contains(n));
    if any(&["rate limit", "abuse detection"]) {
        ErrorKind::RateLimited
    } else if any(&["saml", "/sso", "single sign-on"]) {
        ErrorKind::Sso
    } else if code == Some(4)
        || any(&[
            "gh auth login",
            "not logged in",
            "bad credentials",
            "http 401",
            "authentication required",
        ])
    {
        ErrorKind::NotLoggedIn
    } else if any(&[
        "error connecting to",
        "check your internet connection",
        "no such host",
        "connection refused",
        "connection reset",
        "network is unreachable",
        "i/o timeout",
        "tls handshake timeout",
        "could not resolve host",
        "context deadline exceeded",
    ]) {
        ErrorKind::Network
    } else {
        ErrorKind::Other
    }
}

/// `gh version 2.63.0 (2024-12-05)` → `(2, 63, 0)`.
pub fn parse_version(text: &str) -> Option<(u32, u32, u32)> {
    let v = text.lines().next()?.strip_prefix("gh version ")?;
    let v = v.split_whitespace().next()?;
    let mut nums = v.split(['.', '-']).map(|n| n.parse::<u32>().ok());
    Some((nums.next()??, nums.next()??, nums.next()??))
}

/// What a flag of a subcommand takes.
#[derive(Clone, Copy)]
enum Flag {
    /// No value; `--draft=false` is refused too, so pitwall and gh cannot read it differently.
    Bool,
    /// A value that must pass the check.
    Value(fn(&str) -> bool),
    /// `-`, and nothing else: gh reads the content from stdin, where [`Gh::write`] puts what the
    /// person confirmed. A path would let gh read a file that changed since.
    Stdin,
}

use Flag::{Bool, Stdin, Value};

fn any_text(v: &str) -> bool {
    !v.is_empty()
}

/// A branch name as git allows it, in a closed alphabet: no `owner:` prefix that would name a
/// fork, no `..`, no `@{`, no component starting with `.`, no trailing `/`, `.` or `.lock`.
fn ref_name(v: &str) -> bool {
    !v.is_empty()
        && v.len() <= 255
        && !v.starts_with(['-', '/'])
        && !v.ends_with(['/', '.'])
        && !v.ends_with(".lock")
        && !v.contains("..")
        && !v.contains("//")
        && !v.contains("/.")
        && !v.starts_with('.')
        && v.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'/'))
}

fn json_fields(v: &str) -> bool {
    !v.is_empty()
        && v.split(',')
            .all(|f| !f.is_empty() && f.bytes().all(|b| b.is_ascii_alphanumeric()))
}

/// The fields of a list, `url` among them: [`Gh::read`] checks every item's URL.
fn json_with_url(v: &str) -> bool {
    json_fields(v) && v.split(',').any(|f| f == "url")
}

fn state(v: &str) -> bool {
    matches!(v, "open" | "closed" | "merged" | "all")
}

fn limit(v: &str) -> bool {
    v.len() <= 4 && number(v)
}

/// Whether `args` makes gh read stdin: a `--body-file` or `--input`, which take `-` only.
pub(crate) fn reads_stdin(args: &[&str]) -> bool {
    args.iter().any(|a| {
        let name = a.split_once('=').map_or(*a, |(n, _)| n);
        matches!(name, "--body-file" | "--input")
    })
}

/// A PR or issue number: digits, no leading zero, no sign.
fn number(v: &str) -> bool {
    !v.is_empty() && v.len() <= 10 && !v.starts_with('0') && v.bytes().all(|b| b.is_ascii_digit())
}

/// `--search` is in no list: GitHub's search syntax has `OR` and parentheses, so free text there
/// can reach past the `repo:` gh adds. A PR is found by its branch with `--head`.
const PR_LIST: &[(&str, Flag)] = &[
    ("--state", Value(state)),
    ("--limit", Value(limit)),
    ("--json", Value(json_with_url)),
    ("--head", Value(ref_name)),
    ("--base", Value(ref_name)),
];
const ISSUE_LIST: &[(&str, Flag)] = &[
    ("--state", Value(state)),
    ("--limit", Value(limit)),
    ("--json", Value(json_with_url)),
];
const JSON_ONLY: &[(&str, Flag)] = &[("--json", Value(json_fields))];
const PR_DIFF: &[(&str, Flag)] = &[("--patch", Bool), ("--name-only", Bool)];
const PR_CREATE: &[(&str, Flag)] = &[
    ("--base", Value(ref_name)),
    ("--head", Value(ref_name)),
    ("--title", Value(any_text)),
    ("--body-file", Stdin),
    ("--draft", Bool),
];
const PR_EDIT: &[(&str, Flag)] = &[("--title", Value(any_text)), ("--body-file", Stdin)];
const NO_FLAGS: &[(&str, Flag)] = &[];

/// One subcommand's rule: whether it takes a numeric selector, its flags, and the flags it must
/// be given.
struct Sub {
    access: Access,
    selector: bool,
    flags: &'static [(&'static str, Flag)],
    required: &'static [&'static str],
}

/// The allowlist of `gh <noun> <verb>`. `pr ready` takes no flag: `--undo` would turn a PR back
/// into a draft, which nobody confirmed. `pr create` needs `--head` and `--base`: without them gh
/// reads the branch from the git repository of the current folder. A list needs `--json` with
/// `url`, which [`Gh::read`] checks.
fn sub(noun: &str, verb: &str) -> Option<Sub> {
    use Access::{Read, Write};
    const NONE: &[&str] = &[];
    const LIST: &[&str] = &["--json"];
    const CREATE: &[&str] = &["--head", "--base"];
    let (access, selector, flags, required) = match (noun, verb) {
        ("repo", "view") => (Read, false, JSON_ONLY, NONE),
        ("issue", "list") => (Read, false, ISSUE_LIST, LIST),
        ("issue", "view") => (Read, true, JSON_ONLY, NONE),
        ("pr", "list") => (Read, false, PR_LIST, LIST),
        ("pr", "view") => (Read, true, JSON_ONLY, NONE),
        ("pr", "diff") => (Read, true, PR_DIFF, NONE),
        ("pr", "create") => (Write, false, PR_CREATE, CREATE),
        ("pr", "edit") => (Write, true, PR_EDIT, NONE),
        ("pr", "ready") => (Write, true, NO_FLAGS, NONE),
        _ => return None,
    };
    Some(Sub {
        access,
        selector,
        flags,
        required,
    })
}

/// Checks a subcommand's arguments: long flags from its list only (`--name value` or
/// `--name=value`), its required flags, and exactly one number when it takes a selector. A value
/// given as its own argument must not start with `-`; `--` is refused, as it would turn the
/// `--repo` added after it into an argument.
fn sub_args_ok(rest: &[&str], sub: &Sub) -> bool {
    let mut seen: Vec<&str> = Vec::new();
    let mut selector = false;
    let mut it = rest.iter();
    while let Some(&arg) = it.next() {
        if !arg.starts_with('-') {
            if !sub.selector || selector || !number(arg) {
                return false;
            }
            selector = true;
            continue;
        }
        let (name, inline) = match arg.split_once('=') {
            Some((n, v)) => (n, Some(v)),
            None => (arg, None),
        };
        let Some(&(name, flag)) = sub.flags.iter().find(|(n, _)| *n == name) else {
            return false;
        };
        // gh keeps the last of a repeated flag: the person would read the first.
        if seen.contains(&name) {
            return false;
        }
        seen.push(name);
        if matches!(flag, Bool) {
            if inline.is_some() {
                return false;
            }
            continue;
        }
        let value = match inline {
            Some(v) => v,
            None => match it.next() {
                Some(&"-") if matches!(flag, Stdin) => "-",
                Some(v) if !v.starts_with('-') => v,
                _ => return false,
            },
        };
        let ok = match flag {
            Value(check) => check(value),
            Stdin => value == "-",
            Bool => false,
        };
        if !ok {
            return false;
        }
    }
    selector == sub.selector && sub.required.iter().all(|r| seen.contains(r))
}

/// Whether `args` is an allowed read, an allowed write, or neither, for a [`Gh`] that holds
/// `repo`. `--repo`, `-R` and `--hostname` are in no list: the wrapper adds them.
pub fn access(args: &[&str], repo: &Repo) -> Option<Access> {
    match args {
        ["--version"] | ["auth", "status"] => Some(Access::Read),
        ["api", rest @ ..] => api_access(rest, repo),
        [noun, verb, rest @ ..] => {
            let sub = sub(noun, verb)?;
            sub_args_ok(rest, &sub).then_some(sub.access)
        }
        _ => None,
    }
}

/// `gh api`'s flags that take a value. `--hostname` is not one of them: the wrapper adds it, and
/// neither are `--jq` and `--template`: [`Gh::read_filtered`] adds them, from a [`Literal`].
const API_VALUE_FLAGS: &[&str] = &[
    "-X",
    "--method",
    "-f",
    "--raw-field",
    "-F",
    "--field",
    "-H",
    "--header",
    "--input",
    "--cache",
    "-p",
    "--preview",
];

/// `--verbose` is left out: it prints the request, headers included.
const API_BOOL_FLAGS: &[&str] = &["-i", "--include", "--paginate", "--silent", "--slurp"];

/// The headers a call may set. Anything else, a method override above all, is refused.
const API_HEADERS: &[&str] = &["accept", "x-github-api-version"];

#[derive(Default)]
struct ApiCall<'a> {
    endpoint: Option<&'a str>,
    methods: Vec<&'a str>,
    /// `-f` values: sent as strings, never read from a file.
    raw_fields: Vec<&'a str>,
    /// `-F` values: gh reads `key=@file` from the file, and `@-` from stdin.
    typed_fields: Vec<&'a str>,
    headers: Vec<&'a str>,
    input: Option<&'a str>,
    /// A flag that changes neither the request's target nor its content (`--paginate`,
    /// `--cache`…): fine on a read, refused on the write.
    extras: bool,
}

/// `--name=value`, `-Xvalue` and `-X=value` into a name and a value, as gh's flag parser (pflag)
/// reads them; anything else is a name alone. Reading them differently would let a value past the
/// checks that gh then sees otherwise.
fn split_flag(arg: &str) -> (&str, Option<&str>) {
    if arg.starts_with("--") {
        return match arg.split_once('=') {
            Some((n, v)) => (n, Some(v)),
            None => (arg, None),
        };
    }
    if arg.len() > 2 && arg.starts_with('-') && arg.is_char_boundary(2) {
        let value = &arg[2..];
        return (&arg[..2], Some(value.strip_prefix('=').unwrap_or(value)));
    }
    (arg, None)
}

/// Parses `gh api`'s arguments. An unknown flag or a second endpoint refuses the whole call.
fn parse_api<'a>(args: &[&'a str]) -> Option<ApiCall<'a>> {
    let mut call = ApiCall::default();
    let mut it = args.iter();
    while let Some(&arg) = it.next() {
        if !arg.starts_with('-') {
            if call.endpoint.replace(arg).is_some() {
                return None;
            }
            continue;
        }
        let (name, inline) = split_flag(arg);
        // `-itrue` is `--include=true` to a reader that knows the flag takes no value, but
        // `-i -t rue` to pflag: no value at all is the one reading both agree on.
        if API_BOOL_FLAGS.contains(&name) {
            if inline.is_some() {
                return None;
            }
            call.extras = true;
            continue;
        }
        if !API_VALUE_FLAGS.contains(&name) {
            return None;
        }
        let value = match inline {
            Some(v) => v,
            None => it.next()?,
        };
        match name {
            "-X" | "--method" => call.methods.push(value),
            "-f" | "--raw-field" => call.raw_fields.push(value),
            "-F" | "--field" => call.typed_fields.push(value),
            "-H" | "--header" => call.headers.push(value),
            // gh reads the last `--input`; the person would read the first.
            "--input" => {
                if call.input.replace(value).is_some() {
                    return None;
                }
            }
            _ => call.extras = true,
        }
    }
    Some(call)
}

/// Characters gh reads as a placeholder it fills from the current folder's git repository:
/// `{owner}`, and the older `:owner`, `:repo` and `:branch`. Refused in a `-F` value, and in an
/// endpoint as [`endpoint_segments`] says, though gh runs in an empty folder anyway.
const PLACEHOLDER: [char; 3] = ['{', '}', ':'];

/// The path of an endpoint, split into segments, or `None` when it cannot be checked: a URL
/// (another host), a placeholder, a control character, a `%` escape, a blank or a `.` / `..`
/// segment that could hide a segment from this check but not from the server.
///
/// gh fills `:owner`, `:repo` and `:branch` anywhere in the endpoint, query included, so a `:` in
/// the query must have a digit after it: a time such as `since=2026-01-02T00:00:00Z` passes.
fn endpoint_segments(endpoint: &str) -> Option<Vec<&str>> {
    if endpoint.contains(['{', '}', '\\']) || endpoint.contains(char::is_control) {
        return None;
    }
    let (path, query) = endpoint.split_once(['?', '#']).unwrap_or((endpoint, ""));
    if path.contains([':', '%']) || path.contains(char::is_whitespace) {
        return None;
    }
    if !query
        .split(':')
        .skip(1)
        .all(|after| after.starts_with(|c: char| c.is_ascii_digit()))
    {
        return None;
    }
    let segments: Vec<&str> = path.trim_matches('/').split('/').collect();
    if segments.iter().any(|s| *s == "." || *s == "..") {
        return None;
    }
    Some(segments)
}

/// Whether `segments` stay in `repo`: `repos/OWNER/NAME/...`, or `rate_limit`, which reads no
/// repository. Everything else (`search/issues`, another repository, `graphql`, which goes
/// through [`Gh::graphql`] only) can bring in text an outsider controls.
fn in_repo(segments: &[&str], repo: &Repo) -> bool {
    match segments {
        ["rate_limit"] => true,
        ["repos", o, r, ..] => {
            o.eq_ignore_ascii_case(repo.owner()) && r.eq_ignore_ascii_case(repo.name())
        }
        _ => false,
    }
}

fn api_access(args: &[&str], repo: &Repo) -> Option<Access> {
    let call = parse_api(args)?;
    let endpoint = call.endpoint?;
    let segments = endpoint_segments(endpoint)?;
    // Anywhere in a segment, not only at its start: a branch read with `merge` in its name is
    // refused too, which is the cheaper mistake.
    if !in_repo(&segments, repo)
        || segments
            .iter()
            .any(|s| s.to_ascii_lowercase().contains("merge"))
    {
        return None;
    }
    // A CR or LF would add a header of its own.
    let headers_ok = call.headers.iter().all(|h| {
        !h.contains(char::is_control)
            && h.split_once(':').is_some_and(|(name, _)| {
                API_HEADERS.contains(&name.trim().to_ascii_lowercase().as_str())
            })
    });
    // `-F key=@file` sends a file pitwall never looked at; `key` alone is not a field.
    let typed_ok = call.typed_fields.iter().all(|f| {
        !f.contains(PLACEHOLDER) && f.split_once('=').is_some_and(|(_, v)| !v.starts_with('@'))
    });
    if !headers_ok || !typed_ok {
        return None;
    }
    let all = |m: &str| call.methods.iter().all(|x| x.eq_ignore_ascii_case(m));
    let no_fields = call.raw_fields.is_empty() && call.typed_fields.is_empty();
    // gh sends POST, not GET, as soon as a field is added and no method is given.
    let get = if call.methods.is_empty() {
        no_fields
    } else {
        all("GET")
    };
    if get && call.input.is_none() {
        return Some(Access::Read);
    }
    // The one REST write: a review on a PR of this repository, its body on stdin.
    let review = matches!(segments[..], ["repos", _, _, "pulls", n, "reviews"] if number(n));
    let post = !call.methods.is_empty() && all("POST");
    let input_ok = call.input == Some("-");
    (review && post && no_fields && input_ok && !call.extras).then_some(Access::Write)
}

/// A GraphQL variable. A string goes in with `-f`, which never reads a file; a number with `-F`,
/// which gh sends as a number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Var<'a> {
    Str(&'a str),
    Int(u64),
}

/// A variable name GraphQL accepts, and never `query` or `operationName`, which gh sends as the
/// request's own fields instead of variables, nor `owner` or `name`, which the wrapper sets.
fn var_name(name: &str) -> bool {
    !matches!(name, "query" | "operationName" | "owner" | "name")
        && name
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// The one root a query may read: this repository, through the variables the wrapper sets.
const GRAPHQL_ROOT: &str = "{repository(owner:$owner,name:$name){";

/// Whether `query`, spaces aside, is `query [Name][(variables)]` (or nothing) and then exactly
/// one root field, [`GRAPHQL_ROOT`], closed at the end: no `search`, `node`, `user` or second
/// root that a variable could point outside the repository, no fragment defined after it. No
/// comment and no string either: either could hide a brace from this count but not from GitHub's
/// parser. A string goes in as a variable.
fn graphql_in_repo(query: &str) -> bool {
    if query.contains(['#', '"']) {
        return false;
    }
    let q: String = query.chars().filter(|c| !c.is_whitespace()).collect();
    let mut rest = q.as_str();
    if let Some(r) = rest.strip_prefix("query") {
        rest = r.trim_start_matches(|c: char| c.is_ascii_alphanumeric() || c == '_');
        if let Some(r) = rest.strip_prefix('(') {
            let Some((_, r)) = r.split_once(')') else {
                return false;
            };
            rest = r;
        }
    }
    let Some(body) = rest.strip_prefix(GRAPHQL_ROOT) else {
        return false;
    };
    // Inside the repository's braces: depth 0 closes them, and only the query's `}` follows.
    let mut depth = 0_usize;
    for (i, c) in body.char_indices() {
        match c {
            '{' => depth += 1,
            '}' if depth == 0 => return &body[i..] == "}}",
            '}' => depth -= 1,
            _ => {}
        }
    }
    false
}

/// The arguments of a GraphQL read in `repo`, or `None` for a mutation, a query that reads
/// outside the repository ([`graphql_in_repo`]) or a bad variable name. Only the query is checked
/// for `mutation`: a variable is data and may hold the word.
fn graphql_args(
    query: Literal,
    vars: &[(&'static str, Var<'_>)],
    repo: &Repo,
) -> Option<Vec<String>> {
    let query = query.as_str();
    if query.to_ascii_lowercase().contains("mutation")
        || !graphql_in_repo(query)
        || !vars.iter().all(|(n, _)| var_name(n))
    {
        return None;
    }
    let mut args = vec![
        "api".to_owned(),
        "graphql".to_owned(),
        "-f".to_owned(),
        format!("query={query}"),
        "-f".to_owned(),
        format!("owner={}", repo.owner()),
        "-f".to_owned(),
        format!("name={}", repo.name()),
    ];
    for (name, var) in vars {
        let (flag, value) = match var {
            Var::Str(s) => ("-f", format!("{name}={s}")),
            Var::Int(n) => ("-F", format!("{name}={n}")),
        };
        args.extend([flag.to_owned(), value]);
    }
    Some(args)
}

/// One item of a list read: its URL, checked to be in the repository.
#[derive(Deserialize)]
struct Item {
    url: String,
}

/// Whether every item of `stdout`, a JSON list, links into `repo`: `https://HOST/OWNER/NAME/...`.
/// A search that reached past `--repo` would show up here, whatever syntax it used.
fn urls_in_repo(stdout: &str, repo: &Repo) -> bool {
    let prefix = format!("https://{}/{}/{}/", repo.host(), repo.owner(), repo.name());
    serde_json::from_str::<Vec<Item>>(stdout).is_ok_and(|items| {
        items.iter().all(|i| {
            i.url
                .get(..prefix.len())
                .is_some_and(|p| p.eq_ignore_ascii_case(&prefix))
        })
    })
}

/// The repository every item of `stdout` links into, when they all agree on one other than
/// `repo` on the same host: what a renamed or moved repository answers. Its owner and name pass
/// [`Repo`]'s checks, so the message that names it carries no text an outsider chose freely.
fn moved_to(stdout: &str, repo: &Repo) -> Option<Repo> {
    let items = serde_json::from_str::<Vec<Item>>(stdout).ok()?;
    let prefix = format!("https://{}/", repo.host());
    let mut found: Option<Repo> = None;
    for item in &items {
        let rest = item
            .url
            .get(..prefix.len())
            .filter(|p| p.eq_ignore_ascii_case(&prefix))?;
        let mut parts = item.url[rest.len()..].split('/');
        let other = Repo::new(repo.host(), parts.next()?, parts.next()?).ok()?;
        match &found {
            Some(f) if !f.same(&other) => return None,
            Some(_) => {}
            None => found = Some(other),
        }
    }
    found.filter(|f| !f.same(repo))
}

/// The user's gh, for one repository and one workspace's state folder.
#[derive(Debug)]
pub struct Gh {
    program: PathBuf,
    repo: Repo,
    state_dir: PathBuf,
    ready: OnceLock<()>,
    timeout: Duration,
    max_stdout: usize,
    #[cfg(test)]
    env: Vec<(String, String)>,
}

impl Gh {
    /// `state_dir` is the workspace's state folder, the parent of the empty folder gh runs in.
    /// Both paths are made absolute against the current folder, once: git ignores a relative
    /// `GIT_CEILING_DIRECTORIES`, and a relative program path would be read against the folder
    /// gh runs in or this one, depending on the platform. A bare name (`gh`) stays one, for
    /// `PATH` to find.
    pub fn new(
        program: impl Into<PathBuf>,
        repo: Repo,
        state_dir: impl Into<PathBuf>,
    ) -> Result<Self, GhError> {
        let (program, state_dir) = (program.into(), state_dir.into());
        let absolute = |p: &Path| {
            std::path::absolute(p).map_err(|e| GhError {
                kind: ErrorKind::Other,
                command: "gh".into(),
                host: repo.host().to_owned(),
                detail: format!("{}: {e}", p.display()),
            })
        };
        let program = if program.components().count() > 1 {
            absolute(&program)?
        } else {
            program
        };
        let state_dir = absolute(&state_dir)?;
        Ok(Self {
            program,
            repo,
            state_dir,
            ready: OnceLock::new(),
            timeout: TIMEOUT,
            max_stdout: MAX_STDOUT,
            #[cfg(test)]
            env: Vec::new(),
        })
    }

    pub fn program(&self) -> &Path {
        &self.program
    }

    pub fn repo(&self) -> &Repo {
        &self.repo
    }

    pub fn host(&self) -> &str {
        self.repo.host()
    }

    /// Runs an allowed read. A list must link into the repository, item by item.
    pub fn read(&self, args: &[&str]) -> Result<Output, GhError> {
        self.allowed(args, Access::Read)?;
        let out = self.run(&self.full_args(args), args, Access::Read)?;
        if matches!(args, ["pr" | "issue", "list", ..]) && !urls_in_repo(&out.stdout, &self.repo) {
            let mut why = format!("an item of the answer is not in {}", self.repo);
            if let Some(moved) = moved_to(&out.stdout, &self.repo) {
                why.push_str(&format!(
                    "; every item links to {moved}: if the repository was renamed or moved, \
                     check its new name on GitHub, then set repo in [github]"
                ));
            }
            return Err(self.error(ErrorKind::Refused, args, &why));
        }
        Ok(out)
    }

    /// Runs an allowed `gh api` read with `filter` added. The filter is fixed in the source.
    pub fn read_filtered(&self, args: &[&str], filter: Filter) -> Result<Output, GhError> {
        self.allowed(args, Access::Read)?;
        if args.first() != Some(&"api") {
            return Err(self.error(ErrorKind::Refused, args, "a filter is for gh api only"));
        }
        let (flag, text) = match filter {
            Filter::Jq(t) => ("--jq", t),
            Filter::Template(t) => ("--template", t),
        };
        let mut full = self.full_args(args);
        full.extend([flag.to_owned(), text.as_str().to_owned()]);
        self.run(&full, args, Access::Read)
    }

    /// The full argument vector of an allowed write, program first and `--repo` included: what
    /// the person is shown and confirms, and what [`Gh::write`] runs, word for word.
    pub fn write_command(&self, args: &[&str]) -> Result<Vec<String>, GhError> {
        self.allowed(args, Access::Write)?;
        let Some(program) = self.program.to_str() else {
            return Err(self.error(
                ErrorKind::Refused,
                args,
                "gh's path is not UTF-8, so it cannot be shown as it runs",
            ));
        };
        let mut command = vec![program.to_owned()];
        command.extend(self.full_args(args));
        Ok(command)
    }

    /// Runs an allowed write, spending the confirmation for it. The confirmation must be for
    /// exactly [`Gh::write_command`]'s answer and for `input`, which gh reads on stdin
    /// (`--body-file -`, `--input -`): gh is handed the content kept by the confirmation, so no
    /// file is read again between the person's yes and the write.
    pub fn write(
        &self,
        ok: Confirmed,
        args: &[&str],
        input: Option<&[u8]>,
    ) -> Result<Output, GhError> {
        let command = self.write_command(args)?;
        let input = ok
            .spend(&command, input)
            .map_err(|why| self.error(ErrorKind::Refused, args, &why))?;
        self.run_with(&command[1..], args, Access::Write, input)
    }

    /// Runs a GraphQL read: `api graphql --hostname HOST -f query=… -f owner=… -f name=…
    /// [-f|-F name=value]…`. The query is a [`Literal`], so no outside text can become part of
    /// it, and reads from `repository(owner: $owner, name: $name)` alone, with both variables
    /// set here from the repository.
    pub fn graphql(
        &self,
        query: Literal,
        vars: &[(&'static str, Var<'_>)],
    ) -> Result<Output, GhError> {
        let shown = ["api", "graphql"];
        let Some(args) = graphql_args(query, vars, &self.repo) else {
            return Err(self.error(
                ErrorKind::Refused,
                &shown,
                "a mutation, a read outside repository(owner: $owner, name: $name), \
                 or a bad variable name",
            ));
        };
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        self.run(&self.full_args(&args), &shown, Access::Read)
    }

    /// The version and login checks, run the first time a GitHub feature is used. Only success
    /// is remembered, so `gh auth login` in another terminal fixes a failure without a restart.
    pub fn ensure_ready(&self) -> Result<(), GhError> {
        if self.ready.get().is_some() {
            return Ok(());
        }
        let out = self.read(&["--version"])?;
        match parse_version(&out.stdout) {
            Some(v) if v >= MIN_VERSION => {}
            _ => {
                let found = out.stdout.lines().next().unwrap_or_default().trim();
                return Err(self.error(ErrorKind::TooOld, &["--version"], found));
            }
        }
        self.read(&["auth", "status"]).map_err(|mut e| {
            if !matches!(
                e.kind,
                ErrorKind::Network | ErrorKind::RateLimited | ErrorKind::Timeout
            ) {
                e.kind = ErrorKind::NotLoggedIn;
            }
            e
        })?;
        self.ready.get_or_init(|| ());
        Ok(())
    }

    fn allowed(&self, args: &[&str], want: Access) -> Result<(), GhError> {
        if access(args, &self.repo) == Some(want) {
            return Ok(());
        }
        Err(self.error(ErrorKind::Refused, args, &format!("not an allowed {want}")))
    }

    /// `args` with the repository added: `--hostname HOST` for `auth status` and `api`, the
    /// repository as the argument of `repo view`, and `--repo HOST/OWNER/NAME` after the
    /// selector (or the two words) of the rest.
    fn full_args(&self, args: &[&str]) -> Vec<String> {
        let repo = self.repo.to_string();
        let host = self.host();
        let mut out: Vec<String> = Vec::with_capacity(args.len() + 3);
        let at = match args {
            ["--version"] => return vec!["--version".into()],
            ["auth", "status"] => {
                return ["auth", "status", "--hostname", host]
                    .map(String::from)
                    .into();
            }
            ["api", ..] => {
                out.extend(["api", "--hostname", host].map(String::from));
                out.extend(args[1..].iter().map(|a| (*a).to_owned()));
                return out;
            }
            ["repo", "view", ..] => {
                out.extend(["repo", "view", &repo].map(String::from));
                out.extend(args[2..].iter().map(|a| (*a).to_owned()));
                return out;
            }
            [_, _, sel, ..] if !sel.starts_with('-') => 3,
            _ => 2.min(args.len()),
        };
        out.extend(args[..at].iter().map(|a| (*a).to_owned()));
        out.extend(["--repo".to_owned(), repo]);
        out.extend(args[at..].iter().map(|a| (*a).to_owned()));
        out
    }

    /// The empty folder gh runs in, made 0700 inside the state folder the first time. It must
    /// be a real folder, not a link. Anything found in it (a `.DS_Store`, or a `.git` that would
    /// give gh a repository) is removed, links unfollowed, so it is empty when gh starts.
    fn neutral_dir(&self) -> Result<PathBuf, String> {
        let dir = self.state_dir.join(GH_CWD);
        let fail = |e: io::Error| format!("{}: {e}", dir.display());
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .map_err(fail)?;
        if !fs::symlink_metadata(&dir).map_err(fail)?.is_dir() {
            return Err(format!("{} is not a folder", dir.display()));
        }
        for entry in fs::read_dir(&dir).map_err(fail)? {
            let path = entry.map_err(fail)?.path();
            let gone =
                |e: io::Error| format!("emptying {}: {}: {e}", dir.display(), path.display());
            // Another call emptying it at the same time is not an error.
            let removed = match fs::symlink_metadata(&path) {
                Ok(m) if m.is_dir() => fs::remove_dir_all(&path),
                Ok(_) => fs::remove_file(&path),
                Err(e) => Err(e),
            };
            match removed {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(gone(e)),
                _ => {}
            }
        }
        Ok(dir)
    }

    /// Spawns gh with `full` and a clean environment, in an empty folder, and waits at most
    /// [`TIMEOUT`] for it. `shown` is what an error names; `access` says whether a timeout may
    /// have left a write done.
    fn run(&self, full: &[String], shown: &[&str], access: Access) -> Result<Output, GhError> {
        self.run_with(full, shown, access, None)
    }

    /// [`Gh::run`], with `input` written to gh's stdin when there is one.
    fn run_with(
        &self,
        full: &[String],
        shown: &[&str],
        access: Access,
        input: Option<Vec<u8>>,
    ) -> Result<Output, GhError> {
        let cwd = self
            .neutral_dir()
            .map_err(|e| self.error(ErrorKind::Other, shown, &e))?;
        let mut cmd = Command::new(&self.program);
        cmd.args(full)
            .current_dir(&cwd)
            // Its own process group, so a timeout stops whatever gh started too.
            .process_group(0)
            .stdin(if input.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(test)]
        cmd.envs(self.env.iter().map(|(k, v)| (k, v)));
        // The host and repo are always explicit: variables meant for another project must not
        // redirect a call, and nothing may prompt or format for a terminal nobody sees. Debug
        // output would print requests and headers into what pitwall reads as gh's answer.
        for var in [
            "GH_HOST",
            "GH_REPO",
            "GH_FORCE_TTY",
            "GH_DEBUG",
            "DEBUG",
            "CLICOLOR_FORCE",
        ] {
            cmd.env_remove(var);
        }
        // No git repository either: none in the empty folder, none above it, none named.
        for var in ["GIT_DIR", "GIT_WORK_TREE"] {
            cmd.env_remove(var);
        }
        cmd.env("GIT_CEILING_DIRECTORIES", &self.state_dir)
            .env("GH_PROMPT_DISABLED", "1")
            .env("GH_NO_UPDATE_NOTIFIER", "1")
            .env("NO_COLOR", "1");
        let mut child = cmd.spawn().map_err(|e| {
            let kind = if e.kind() == io::ErrorKind::NotFound {
                ErrorKind::NotFound
            } else {
                ErrorKind::Other
            };
            let detail = format!("{}: {e}", self.program.display());
            self.error(kind, shown, &detail)
        })?;
        // Written on a thread of its own, so a gh that fills its stdout before reading all of
        // stdin cannot block both sides. A write that fails is checked once gh has exited.
        let fed = match (input, child.stdin.take()) {
            (Some(bytes), Some(mut pipe)) => {
                let (tx, rx) = mpsc::channel();
                thread::spawn(move || tx.send(io::Write::write_all(&mut pipe, &bytes)));
                Some(rx)
            }
            _ => None,
        };
        let deadline = Instant::now() + self.timeout;
        let no_answer = match access {
            Access::Read => format!("no answer in {} s", self.timeout.as_secs()),
            Access::Write => format!(
                "no answer in {} s; the write may have reached GitHub anyway: check it there \
                 before trying again",
                self.timeout.as_secs()
            ),
        };
        let captured = capture(&mut child, deadline, self.max_stdout);
        let captured = match captured {
            Ok(c) => c,
            Err(fail) => {
                stop(&mut child);
                let (kind, detail) = match fail {
                    Fail::Timeout => (ErrorKind::Timeout, no_answer),
                    Fail::TooLarge => (
                        ErrorKind::TooLarge,
                        format!("more than {} bytes of output", self.max_stdout),
                    ),
                    Fail::Io(e) => (ErrorKind::Other, format!("reading gh's output: {e}")),
                };
                return Err(self.error(kind, shown, &detail));
            }
        };
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(5)),
                Ok(None) => {
                    stop(&mut child);
                    return Err(self.error(ErrorKind::Timeout, shown, &no_answer));
                }
                Err(e) => {
                    stop(&mut child);
                    return Err(self.error(ErrorKind::Other, shown, &format!("waiting: {e}")));
                }
            }
        };
        let stdout = String::from_utf8_lossy(&captured.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&captured.stderr).into_owned();
        if let Some(rx) = fed {
            let left = deadline.saturating_duration_since(Instant::now());
            let written = match rx.recv_timeout(left) {
                Ok(Ok(())) => None,
                Ok(Err(e)) => Some(e.to_string()),
                Err(_) => Some("gh did not read it in time".to_owned()),
            };
            if let Some(why) = written.filter(|_| status.success()) {
                let detail = format!("writing the content to gh's stdin: {why}");
                return Err(self.error(ErrorKind::Other, shown, &detail));
            }
        }
        if status.success() {
            return Ok(Output { stdout, stderr });
        }
        let kind = classify(status.code(), &stderr);
        let mut detail = stderr.trim().to_owned();
        if detail.is_empty() {
            detail = match status.code() {
                Some(c) => format!("exit status {c}"),
                None => "killed by a signal".into(),
            };
        }
        Err(self.error(kind, shown, &detail))
    }

    fn error(&self, kind: ErrorKind, args: &[&str], detail: &str) -> GhError {
        // Enough words to say which call it was: the leading ones that are plain words, so a
        // title, a body or a query (`--title=…`, `q=…`) never gets in.
        let plain = |w: &str| {
            !w.starts_with('-')
                && w.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'/'))
        };
        let words: Vec<&str> = args
            .iter()
            .copied()
            .take_while(|w| plain(w))
            .take(3)
            .collect();
        GhError {
            kind,
            command: format!("gh {}", words.join(" ")),
            host: self.host().to_owned(),
            detail: detail.to_owned(),
        }
    }
}

pub(crate) struct Captured {
    pub(crate) stdout: Vec<u8>,
    pub(crate) stderr: Vec<u8>,
}

pub(crate) enum Fail {
    Timeout,
    TooLarge,
    Io(io::Error),
}

/// Up to `cap` bytes of `r`. With `drain`, the rest is read and dropped so the writer never
/// blocks on a full pipe; without, reading stops at `cap + 1` bytes, which marks it too large.
fn read_capped(mut r: impl Read, cap: usize, drain: bool) -> io::Result<Vec<u8>> {
    let mut buf = Vec::new();
    r.by_ref()
        .take(u64::try_from(cap).unwrap_or(u64::MAX).saturating_add(1))
        .read_to_end(&mut buf)?;
    if drain {
        buf.truncate(cap);
        io::copy(&mut r, &mut io::sink())?;
    }
    Ok(buf)
}

/// Reads the child's stdout and stderr on two threads, until both close or `deadline` passes.
/// The threads are never joined: a process gh started could keep a pipe open past the deadline,
/// and the channel lets this give up on them instead of hanging.
pub(crate) fn capture(
    child: &mut Child,
    deadline: Instant,
    max_stdout: usize,
) -> Result<Captured, Fail> {
    let (tx, rx) = mpsc::channel();
    let (Some(out), Some(err)) = (child.stdout.take(), child.stderr.take()) else {
        return Err(Fail::Io(io::Error::other("no pipe to the program")));
    };
    let tx_err = tx.clone();
    thread::spawn(move || tx.send((true, read_capped(out, max_stdout, false))));
    thread::spawn(move || tx_err.send((false, read_capped(err, MAX_STDERR, true))));
    let (mut stdout, mut stderr) = (None, None);
    while stdout.is_none() || stderr.is_none() {
        let left = deadline.saturating_duration_since(Instant::now());
        let (is_stdout, read) = match rx.recv_timeout(left) {
            Ok(got) => got,
            Err(mpsc::RecvTimeoutError::Timeout) => return Err(Fail::Timeout),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(Fail::Io(io::Error::other("a reader of the output stopped")));
            }
        };
        let bytes = read.map_err(Fail::Io)?;
        if is_stdout {
            if bytes.len() > max_stdout {
                return Err(Fail::TooLarge);
            }
            stdout = Some(bytes);
        } else {
            stderr = Some(bytes);
        }
    }
    Ok(Captured {
        stdout: stdout.unwrap_or_default(),
        stderr: stderr.unwrap_or_default(),
    })
}

/// Kills a child that is being given up on, with every process in its group (gh's own
/// children), and reaps it. std has no call for a group and `unsafe` is forbidden, so the group
/// goes to `kill`.
pub(crate) fn stop(child: &mut Child) {
    // All three fail only when the processes are already gone, which is what is wanted.
    #[expect(
        clippy::let_underscore_must_use,
        reason = "best-effort: the group may have exited already"
    )]
    let _ = Command::new("kill")
        .args(["-KILL", "--", &format!("-{}", child.id())])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    #[expect(
        clippy::let_underscore_must_use,
        reason = "best-effort: the child may have exited already"
    )]
    let _ = child.kill();
    #[expect(
        clippy::let_underscore_must_use,
        reason = "best-effort: reaping a child that was just killed"
    )]
    let _ = child.wait();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    fn acme() -> Repo {
        Repo::parse("acme/widgets").unwrap()
    }

    fn check(a: &[&str]) -> Option<Access> {
        access(a, &acme())
    }

    fn strs(a: &[String]) -> Vec<&str> {
        a.iter().map(String::as_str).collect()
    }

    const READS: &[&[&str]] = &[
        &["--version"],
        &["auth", "status"],
        &["repo", "view", "--json", "defaultBranchRef"],
        &[
            "issue",
            "list",
            "--state",
            "open",
            "--limit",
            "100",
            "--json",
            "number,title,labels,url",
        ],
        &["issue", "view", "42", "--json", "body"],
        &[
            "pr", "list", "--state", "all", "--limit", "100", "--head", "feat/1-x", "--json", "url",
        ],
        &[
            "pr",
            "list",
            "--head",
            "feat/1-x",
            "--base=main",
            "--state=open",
            "--json=number,url",
        ],
        &[
            "pr",
            "view",
            "57",
            "--json",
            "reviews,comments,reviewDecision",
        ],
        &["pr", "view", "--json", "url", "57"],
        &["pr", "diff", "57", "--patch"],
        &["pr", "diff", "57", "--name-only"],
        &["api", "rate_limit"],
        &[
            "api",
            "repos/acme/widgets/issues?since=2026-01-02T00:00:00Z",
        ],
        &["api", "repos/acme/widgets/pulls/57/comments", "-i"],
        &["api", "/repos/Acme/Widgets/pulls"],
        &[
            "api",
            "-X",
            "GET",
            "repos/acme/widgets/issues",
            "-f",
            "state=open",
        ],
        &[
            "api",
            "--method=get",
            "repos/acme/widgets/issues",
            "-F",
            "per_page=100",
            "--paginate",
        ],
        &[
            "api",
            "-X=GET",
            "repos/acme/widgets/issues",
            "-f",
            "q=repo:x {owner}",
        ],
        &[
            "api",
            "-XGET",
            "repos/acme/widgets/issues",
            "-f",
            "body=@not-a-file",
        ],
        &["api", "repos/acme/widgets/pulls?per_page=100&q=a%20b"],
        &[
            "api",
            "-H",
            "Accept: application/vnd.github.raw",
            "repos/acme/widgets/readme",
        ],
    ];

    const WRITES: &[&[&str]] = &[
        &[
            "pr",
            "create",
            "--base",
            "main",
            "--head",
            "feat/1-x",
            "--draft",
            "--title",
            "T",
            "--body-file",
            "-",
        ],
        &[
            "pr",
            "create",
            "--head=feat/1-x",
            "--base=release/2.0",
            "--title=-starts with a dash",
            "--body-file=-",
        ],
        &["pr", "edit", "57", "--title", "T"],
        &["pr", "edit", "57", "--body-file", "-"],
        &["pr", "ready", "57"],
        &[
            "api",
            "-X",
            "POST",
            "repos/acme/widgets/pulls/57/reviews",
            "--input",
            "-",
        ],
        &[
            "api",
            "-X",
            "POST",
            "repos/Acme/Widgets/pulls/57/reviews",
            "--input",
            "-",
        ],
    ];

    /// Each rule of the allowlist, with calls it refuses. Each call is one the rest of the
    /// allowlist accepts, so it fails the test if its rule goes.
    const REFUSED: &[(&str, &[&[&str]])] = &[
        ("nothing", &[&[], &["pr"]]),
        (
            "a subcommand in no list",
            &[
                &["pr", "merge", "57"],
                &["pr", "merge", "57", "--squash", "--auto"],
                &["pr", "close", "57"],
                &["pr", "comment", "57", "--body", "x"],
                &["pr", "review", "57", "--approve"],
                &["pr", "checkout", "57"],
                &["issue", "close", "42"],
                &["issue", "comment", "42", "--body", "x"],
                &["repo", "delete", "acme/widgets", "--yes"],
                &["repo", "edit", "acme/widgets"],
                &["auth", "token"],
                &["auth", "logout"],
                &["alias", "set", "m", "pr merge"],
                &["extension", "install", "x/y"],
            ],
        ),
        (
            "auth status takes no flag: the wrapper adds the host",
            &[
                &["auth", "status", "--show-token"],
                &["auth", "status", "-t"],
                &["auth", "status", "--hostname", "github.com"],
                &["auth", "status", "--active"],
            ],
        ),
        (
            "a flag not in the subcommand's list",
            &[
                &["pr", "view", "57", "--web"],
                &["pr", "view", "57", "--comments"],
                &["pr", "list", "--json", "url", "--template", "{{.}}"],
                &["pr", "list", "--json", "url", "--jq", ".[]"],
                &["pr", "list", "--json", "url", "--search", "head:feat/1-x"],
                &[
                    "pr",
                    "list",
                    "--json",
                    "url",
                    "--search",
                    "is:pr kubernetes ) OR ( zzz",
                ],
                &["issue", "list", "--json", "url", "--search=is:open"],
                &["pr", "diff", "57", "--color", "always"],
                &["pr", "ready", "57", "--undo"],
                &[
                    "pr", "create", "--head", "x", "--base", "main", "--fill", "--title", "T",
                ],
                &[
                    "pr", "create", "--head", "x", "--base", "main", "--title", "T", "--body", "B",
                ],
                &[
                    "pr",
                    "create",
                    "--head",
                    "x",
                    "--base",
                    "main",
                    "--reviewer",
                    "x",
                ],
                &["pr", "create", "--head", "x", "--base", "main", "--web"],
                &["pr", "edit", "57", "--add-label", "x"],
                &["pr", "edit", "57", "--base", "main"],
                &["issue", "view", "42", "--comments"],
                &["issue", "list", "--json", "url", "--assignee", "@me"],
                &["repo", "view", "--web"],
            ],
        ),
        (
            "short flags, which no list has: pflag reads their values differently",
            &[
                &["pr", "list", "--json", "url", "-L5"],
                &["pr", "view", "57", "-q.x"],
                &["pr", "create", "--head", "x", "--base", "main", "-F/x"],
                &["pr", "create", "--head", "x", "--base", "main", "-d"],
            ],
        ),
        (
            "a bad value",
            &[
                &["pr", "list", "--json", "url", "--state", "x"],
                &["pr", "list", "--json", "url", "--limit", "0"],
                &["pr", "list", "--json", "url", "--limit", "99999"],
                &["pr", "list", "--json", "url", "--limit=-1"],
                &["pr", "view", "57", "--json", "url;id"],
                &["pr", "view", "57", "--json", "url,"],
                &["pr", "edit", "57", "--title", "-x"],
                &["pr", "edit", "57", "--title="],
                &[
                    "pr",
                    "create",
                    "--head",
                    "x",
                    "--base",
                    "main",
                    "--draft=false",
                ],
                &["pr", "diff", "57", "--patch=true"],
            ],
        ),
        (
            "a list without url in --json: its items could not be checked",
            &[
                &["pr", "list", "--json", "number"],
                &["issue", "list", "--json=number,title"],
                &["pr", "list", "--json", "urls"],
                &["pr", "list", "--head", "feat/1-x"],
            ],
        ),
        (
            "pr create without --head or --base: gh would read the current folder's branch",
            &[
                &["pr", "create", "--title=T", "--body-file=-"],
                &["pr", "create", "--base", "main", "--title", "T"],
                &["pr", "create", "--head", "feat/1-x", "--title", "T"],
            ],
        ),
        (
            "--head and --base that are not a branch name",
            &[
                &[
                    "pr",
                    "create",
                    "--head",
                    "other-user:branch",
                    "--base",
                    "main",
                ],
                &["pr", "create", "--head", "x", "--base", "a..b"],
                &["pr", "create", "--head", "x/../y", "--base", "main"],
                &["pr", "create", "--head", "x", "--base", "main branch"],
                &["pr", "create", "--head", "x", "--base", "main@{1}"],
                &["pr", "create", "--head", "/x", "--base", "main"],
                &["pr", "create", "--head", "x/", "--base", "main"],
                &["pr", "create", "--head", "x.lock", "--base", "main"],
                &["pr", "create", "--head", ".x", "--base", "main"],
                &["pr", "create", "--head", "x/.y", "--base", "main"],
                &["pr", "create", "--head", "x//y", "--base", "main"],
                &["pr", "create", "--head", "x", "--base", "main."],
                &["pr", "list", "--json", "url", "--head", "x;y"],
                &["pr", "list", "--json", "url", "--base", "$(id)"],
                &["pr", "list", "--json", "url", "--head=-x"],
            ],
        ),
        (
            "a --body-file or --input that is not stdin: gh would read a file again",
            &[
                &["pr", "edit", "57", "--body-file", "/home/x/state/body.md"],
                &["pr", "edit", "57", "--body-file", "body.md"],
                &["pr", "edit", "57", "--body-file=/home/x/.ssh/id_ed25519"],
                &["pr", "edit", "57", "--body-file="],
                &[
                    "api",
                    "-X",
                    "POST",
                    "repos/acme/widgets/pulls/57/reviews",
                    "--input",
                    "/home/x/state/r.json",
                ],
                &[
                    "api",
                    "-X",
                    "POST",
                    "repos/acme/widgets/pulls/57/reviews",
                    "--input=-x",
                ],
            ],
        ),
        (
            "a selector that is not a number",
            &[
                &["pr", "view", "https://github.com/other/repo/pull/1"],
                &["pr", "view", "feat/1-x"],
                &["pr", "view", "#57"],
                &["pr", "view", "057"],
                &["pr", "view", "+57"],
                &["pr", "view", "99999999999"],
                &["pr", "view", "../../x"],
                &["issue", "view", "other/repo#4"],
                &["pr", "ready", "57x"],
            ],
        ),
        (
            "a missing, extra or unexpected selector",
            &[
                &["pr", "view", "--json", "url"],
                &["pr", "view", "57", "58"],
                &["pr", "ready"],
                &["pr", "list", "57", "--json", "url"],
                &["pr", "create", "57", "--head", "x", "--base", "main"],
                &["repo", "view", "57", "--json", "url"],
            ],
        ),
        (
            "--repo, -R and --hostname from a caller",
            &[
                &["pr", "view", "57", "--repo", "other/repo"],
                &["pr", "view", "57", "--repo=other/repo"],
                &["pr", "view", "57", "-R", "other/repo"],
                &["pr", "list", "--json", "url", "-Rother/repo"],
                &["issue", "list", "--json", "url", "--repo", "acme/widgets"],
                &["api", "--hostname", "evil.test", "rate_limit"],
                &["api", "--hostname=evil.test", "rate_limit"],
            ],
        ),
        (
            "-- would make the added --repo an argument",
            &[
                &["pr", "view", "57", "--"],
                &["pr", "list", "--json", "url", "--"],
                &["api", "rate_limit", "--"],
            ],
        ),
        (
            "an endpoint outside the repository: another one, search, GraphQL",
            &[
                &["api", "repos/other/widgets/pulls"],
                &["api", "repos/acme/other/pulls"],
                &["api", "search/issues"],
                &["api", "user"],
                &["api", "graphql"],
                &["api", "GraphQL"],
                &["api", "graphql?x=1"],
                &["api", "/graphql/"],
                &["api", "repos/acme"],
                &["api", "repos"],
                &["api", ""],
            ],
        ),
        (
            "a merge path",
            &[
                &["api", "repos/acme/widgets/pulls/57/merge"],
                &["api", "repos/acme/widgets/pulls/57/MERGE"],
                &["api", "repos/acme/widgets/merges"],
                &["api", "repos/acme/widgets/merge-upstream"],
            ],
        ),
        (
            "an endpoint that hides its path",
            &[
                &["api", "repos/acme/widgets/pulls/57/%6derge"],
                &["api", "repos/acme/widgets/../other/pulls"],
                &["api", "repos/acme/widgets/./pulls"],
                &["api", "repos/acme/widgets/pulls\\57"],
                &["api", "repos/acme/widgets/pulls\n57"],
            ],
        ),
        (
            "a placeholder in an endpoint: gh fills it from the current folder",
            &[
                &["api", "repos/acme/widgets/branches/{branch}"],
                &["api", "repos/acme/widgets/pulls?q={x"],
                &["api", "repos/acme/widgets/pulls?q=x}"],
                &["api", "repos/acme/widgets/commits/:branch"],
                &["api", "repos/acme/widgets/pulls?head=:owner"],
                &[
                    "api",
                    "-X",
                    "POST",
                    "repos/acme/widgets/pulls/57/reviews?{x}",
                    "--input",
                    "-",
                ],
            ],
        ),
        (
            "-F with @ or a placeholder: a file, stdin or the current folder",
            &[
                &[
                    "api",
                    "repos/acme/widgets/issues",
                    "-X",
                    "GET",
                    "-F",
                    "q=@/x/secret",
                ],
                &[
                    "api",
                    "-X",
                    "GET",
                    "repos/acme/widgets/issues",
                    "-F",
                    "q=@-",
                ],
                &["api", "-X", "GET", "repos/acme/widgets/issues", "-Fq=@/x"],
                &[
                    "api",
                    "-X",
                    "GET",
                    "repos/acme/widgets/issues",
                    "--field=q=@/x",
                ],
                &[
                    "api",
                    "-X",
                    "GET",
                    "repos/acme/widgets/issues",
                    "-F",
                    "novalue",
                ],
                &[
                    "api",
                    "-X",
                    "GET",
                    "repos/acme/widgets/issues",
                    "-F",
                    "q={branch}",
                ],
                &[
                    "api",
                    "-X",
                    "GET",
                    "repos/acme/widgets/issues",
                    "-F",
                    "q=:owner",
                ],
                &[
                    "api",
                    "-X",
                    "GET",
                    "repos/acme/widgets/issues",
                    "-F",
                    "q=x}",
                ],
            ],
        ),
        (
            "a header other than Accept and the API version, or one that adds another",
            &[
                &[
                    "api",
                    "-H",
                    "X-HTTP-Method-Override: PUT",
                    "repos/acme/widgets/pulls/57",
                ],
                &["api", "-H", "Authorization: token x", "rate_limit"],
                &["api", "-H", "Accept", "rate_limit"],
                &[
                    "api",
                    "-H",
                    "Accept: x\r\nX-HTTP-Method-Override: PUT",
                    "repos/acme/widgets/pulls/57",
                ],
                &["api", "-H", "Accept: x\n", "rate_limit"],
            ],
        ),
        (
            "--jq and --template from a caller: they come from Gh::read_filtered",
            &[
                &["api", "rate_limit", "--jq", "env"],
                &["api", "rate_limit", "--jq=$ENV"],
                &["api", "rate_limit", "-q", ".x"],
                &["api", "rate_limit", "--template", "{{.}}"],
                &["api", "rate_limit", "-t", "x"],
            ],
        ),
        (
            "a value glued to a bool flag",
            &[
                &["api", "rate_limit", "-iXDELETE"],
                &["api", "rate_limit", "-itrue"],
                &["api", "rate_limit", "--paginate=true"],
                &["api", "rate_limit", "--include=false"],
            ],
        ),
        (
            "gh api flags in no list",
            &[
                &["api", "--verbose", "rate_limit"],
                &["api", "--unknown-flag", "repos/acme/widgets"],
                &["api", "repos/acme/widgets", "repos/acme/widgets/pulls"],
            ],
        ),
        (
            "a REST write that is not a review",
            &[
                &[
                    "api",
                    "repos/acme/widgets/issues/1/comments",
                    "-f",
                    "body=x",
                ],
                &["api", "-X", "DELETE", "repos/acme/widgets/git/refs/heads/x"],
                &["api", "-XPATCH", "repos/acme/widgets/pulls/57"],
                &["api", "repos/acme/widgets/pulls/57", "--input", "-"],
                &["api", "-X", "GET", "-X", "POST", "repos/acme/widgets/pulls"],
                &[
                    "api",
                    "-X=POST",
                    "repos/acme/widgets/issues",
                    "-f",
                    "title=x",
                ],
            ],
        ),
        (
            "a review on another repository, with a field, or not a POST",
            &[
                &[
                    "api",
                    "-X",
                    "POST",
                    "repos/other/widgets/pulls/57/reviews",
                    "--input",
                    "-",
                ],
                &[
                    "api",
                    "-X",
                    "POST",
                    "repos/acme/other/pulls/57/reviews",
                    "--input",
                    "-",
                ],
                &[
                    "api",
                    "-X",
                    "POST",
                    "repos/acme/widgets/pulls/57/reviews",
                    "--input",
                    "-",
                    "-f",
                    "event=APPROVE",
                ],
                &[
                    "api",
                    "-X",
                    "POST",
                    "repos/acme/widgets/pulls/57/reviews",
                    "--input",
                    "-",
                    "-F",
                    "event=APPROVE",
                ],
                &["api", "-X", "POST", "repos/acme/widgets/pulls/57/reviews"],
                &[
                    "api",
                    "-X",
                    "POST",
                    "repos/acme/widgets/pulls/x/reviews",
                    "--input",
                    "-",
                ],
                &[
                    "api",
                    "-X",
                    "PUT",
                    "repos/acme/widgets/pulls/57/reviews",
                    "--input",
                    "-",
                ],
                &["api", "repos/acme/widgets/pulls/57/reviews", "--input", "-"],
            ],
        ),
        (
            "a flag given twice: gh keeps the last, the person reads the first",
            &[
                &["pr", "edit", "57", "--title", "Fix", "--title", "Approve"],
                &["pr", "edit", "57", "--body-file", "-", "--body-file=-"],
                &["pr", "list", "--json", "url", "--head", "a", "--head", "b"],
                &[
                    "api",
                    "-X",
                    "POST",
                    "repos/acme/widgets/pulls/57/reviews",
                    "--input",
                    "/etc/passwd",
                    "--input",
                    "-",
                ],
                &["api", "repos/acme/widgets", "--input", "-", "--input", "-"],
            ],
        ),
        (
            "a review write with a flag that is not its own",
            &[
                &[
                    "api",
                    "-X",
                    "POST",
                    "repos/acme/widgets/pulls/57/reviews",
                    "--input",
                    "-",
                    "--paginate",
                ],
                &[
                    "api",
                    "-X",
                    "POST",
                    "repos/acme/widgets/pulls/57/reviews",
                    "--input",
                    "-",
                    "-i",
                ],
                &[
                    "api",
                    "-X",
                    "POST",
                    "repos/acme/widgets/pulls/57/reviews",
                    "--input",
                    "-",
                    "--cache",
                    "1h",
                ],
            ],
        ),
        (
            "a placeholder in the query, a colon or a blank in the path",
            &[
                &["api", "repos/acme/widgets/issues?creator=:owner"],
                &["api", "repos/acme/widgets/issues?x=1:"],
                &["api", "repos/acme/widgets/issues?x={owner}"],
                &["api", "repos/acme/widgets/branches/:branch"],
                &["api", "repos/acme/widgets/pulls/57/ merge"],
                &["api", "repos/acme/widgets/pulls/57/\u{a0}merge"],
                &["api", "repos/acme/widgets/pulls/57/x-merge"],
            ],
        ),
    ];

    // U9
    #[test]
    fn the_allowlists() {
        for a in READS {
            assert_eq!(check(a), Some(Access::Read), "{a:?}");
        }
        for a in WRITES {
            assert_eq!(check(a), Some(Access::Write), "{a:?}");
        }
        for (rule, calls) in REFUSED {
            for a in *calls {
                assert_eq!(check(a), None, "{rule}: {a:?}");
            }
        }
    }

    #[test]
    fn stdin_is_read_by_body_file_and_input_only() {
        assert!(reads_stdin(&["pr", "edit", "57", "--body-file", "-"]));
        assert!(reads_stdin(&["api", "--input=-"]));
        assert!(!reads_stdin(&["pr", "edit", "57", "--title", "--input x"]));
        assert!(!reads_stdin(&["pr", "ready", "57"]));
    }

    fn refused() -> impl Iterator<Item = &'static &'static [&'static str]> {
        REFUSED.iter().flat_map(|(_, calls)| calls.iter())
    }

    /// A program that does not exist, with a real state folder: a refusal must come back as
    /// `Refused`, never as the `NotFound` a spawn attempt would give.
    struct Absent {
        dir: tempfile::TempDir,
        gh: Gh,
    }

    fn absent() -> Absent {
        let dir = tempfile::tempdir().unwrap();
        let gh = Gh::new("/nonexistent/pitwall-test/gh", acme(), dir.path()).unwrap();
        Absent { dir, gh }
    }

    /// What a write that reads stdin is given in the tests.
    fn input_for(a: &[&str]) -> Option<&'static [u8]> {
        reads_stdin(a).then_some(&b"{}"[..])
    }

    #[test]
    fn refused_calls_never_spawn() {
        let x = absent();
        for a in refused().chain(WRITES) {
            let e = x.gh.read(a).unwrap_err();
            assert_eq!(e.kind, ErrorKind::Refused, "{a:?}");
        }
        for a in refused().chain(READS) {
            let ok = Confirmed::for_test(&["gh"], None).unwrap();
            let e = x.gh.write(ok, a, input_for(a)).unwrap_err();
            assert_eq!(e.kind, ErrorKind::Refused, "{a:?}");
            let e = x.gh.write_command(a).unwrap_err();
            assert_eq!(e.kind, ErrorKind::Refused, "{a:?}");
        }
        let e = x.gh.read(&["pr", "merge", "57"]).unwrap_err();
        assert_eq!(
            e.to_string(),
            "pitwall never runs `gh pr merge 57`: not an allowed read"
        );
        // Only plain leading words reach the message, never a title or a query.
        let e =
            x.gh.read(&["pr", "edit", "--title=\x1b]0;x\x07", "57"])
                .unwrap_err();
        assert_eq!(e.command, "gh pr edit");
        let e = x.gh.read(&["api", "search/issues?q=x y"]).unwrap_err();
        assert_eq!(e.command, "gh api");
        // Nothing was spawned: gh's folder was never made.
        assert!(!x.dir.path().join(GH_CWD).exists());
    }

    #[test]
    fn a_write_needs_the_confirmation_of_that_command() {
        let x = absent();
        let ready = ["pr", "ready", "57"];
        let full = x.gh.write_command(&ready).unwrap();
        assert_eq!(
            full,
            [
                "/nonexistent/pitwall-test/gh",
                "pr",
                "ready",
                "57",
                "--repo",
                "github.com/acme/widgets"
            ]
        );
        let other = Gh::new(
            "/nonexistent/pitwall-test/gh",
            Repo::parse("other/repo").unwrap(),
            x.dir.path(),
        )
        .unwrap();
        let other_full = other.write_command(&ready).unwrap();
        for ok in [
            // What the person sees without the path and --repo is not what runs.
            &["gh", "pr", "ready", "57"][..],
            &strs(&full)[1..],
            &strs(&other_full),
            &["/nonexistent/pitwall-test/gh", "pr", "ready", "58"],
        ] {
            let ok = Confirmed::for_test(ok, None).unwrap();
            let e = x.gh.write(ok, &ready, None).unwrap_err();
            assert_eq!(e.kind, ErrorKind::Refused);
            assert!(
                e.to_string()
                    .contains("not the command the person confirmed"),
                "{e}"
            );
        }
        // A confirmation for this repository, spent on a Gh for another.
        let ok = Confirmed::for_test(&strs(&full), None).unwrap();
        let e = other.write(ok, &ready, None).unwrap_err();
        assert_eq!(e.kind, ErrorKind::Refused);
        let ok = Confirmed::for_test(&strs(&full), None).unwrap();
        let e = x.gh.write(ok, &ready, None).unwrap_err();
        assert_eq!(e.kind, ErrorKind::NotFound);
    }

    #[test]
    fn a_write_needs_the_content_that_was_confirmed() {
        let x = absent();
        let edit = ["pr", "edit", "57", "--body-file", "-"];
        let full = x.gh.write_command(&edit).unwrap();
        for given in [Some(&b"an approval nobody read"[..]), None] {
            let ok = Confirmed::for_test(&strs(&full), Some(b"Closes #42")).unwrap();
            let e = x.gh.write(ok, &edit, given).unwrap_err();
            assert_eq!(e.kind, ErrorKind::Refused, "{given:?}");
            assert!(e.to_string().contains("not the content"), "{e}");
        }
        let ok = Confirmed::for_test(&strs(&full), Some(b"Closes #42")).unwrap();
        let e = x.gh.write(ok, &edit, Some(b"Closes #42")).unwrap_err();
        assert_eq!(e.kind, ErrorKind::NotFound);
    }

    #[test]
    fn allowed_calls_spawn() {
        let x = absent();
        for a in READS {
            let e = x.gh.read(a).unwrap_err();
            assert_eq!(e.kind, ErrorKind::NotFound, "{a:?}");
        }
        for a in WRITES {
            let full = x.gh.write_command(a).unwrap();
            let ok = Confirmed::for_test(&strs(&full), input_for(a)).unwrap();
            let e = x.gh.write(ok, a, input_for(a)).unwrap_err();
            assert_eq!(e.kind, ErrorKind::NotFound, "{a:?}");
        }
        let e = x.gh.ensure_ready().unwrap_err().to_string();
        assert!(
            e.starts_with("GitHub features need the gh CLI: https://cli.github.com"),
            "{e}"
        );
        assert!(e.contains("gh auth login --hostname github.com"), "{e}");
    }

    #[test]
    fn a_filter_is_fixed_and_for_gh_api_only() {
        let x = absent();
        let jq = Filter::Jq(crate::gh_literal!(".[].number"));
        let e = x.gh.read_filtered(&["api", "rate_limit"], jq).unwrap_err();
        assert_eq!(e.kind, ErrorKind::NotFound);
        for a in [
            &["pr", "view", "57"][..],
            &["api", "rate_limit", "--jq", "env"],
        ] {
            let e = x.gh.read_filtered(a, jq).unwrap_err();
            assert_eq!(e.kind, ErrorKind::Refused, "{a:?}");
        }
    }

    #[test]
    fn paths_are_made_absolute_once_and_a_bare_name_is_left_to_path() {
        let here = std::env::current_dir().unwrap();
        let gh = Gh::new("bin/gh", acme(), "state/x").unwrap();
        assert_eq!(gh.program(), here.join("bin/gh"));
        assert_eq!(gh.state_dir, here.join("state/x"));
        // What git reads as the ceiling, and gh's cwd, follow.
        assert!(gh.state_dir.is_absolute());
        let gh = Gh::new("gh", acme(), "/home/x/state").unwrap();
        assert_eq!(gh.program(), Path::new("gh"));
        assert_eq!(gh.state_dir, Path::new("/home/x/state"));
        let gh = Gh::new("./gh", acme(), "/home/x/state").unwrap();
        assert_eq!(gh.program(), here.join("gh"));
        assert!(Gh::new("gh", acme(), "").is_err());
    }

    #[test]
    fn the_wrapper_adds_the_repository() {
        let gh = Gh::new(
            "gh",
            Repo::parse("ghe.acme.test/team/widgets").unwrap(),
            "/home/x/state",
        )
        .unwrap();
        let cases: &[(&[&str], &[&str])] = &[
            (&["--version"], &["--version"]),
            (
                &["auth", "status"],
                &["auth", "status", "--hostname", "ghe.acme.test"],
            ),
            (
                &["api", "rate_limit"],
                &["api", "--hostname", "ghe.acme.test", "rate_limit"],
            ),
            (
                &["repo", "view", "--json", "x"],
                &["repo", "view", "ghe.acme.test/team/widgets", "--json", "x"],
            ),
            (
                &["pr", "view", "57", "--json", "x"],
                &[
                    "pr",
                    "view",
                    "57",
                    "--repo",
                    "ghe.acme.test/team/widgets",
                    "--json",
                    "x",
                ],
            ),
            (
                &["pr", "list", "--json", "x"],
                &[
                    "pr",
                    "list",
                    "--repo",
                    "ghe.acme.test/team/widgets",
                    "--json",
                    "x",
                ],
            ),
            (
                &["pr", "create", "--title", "T"],
                &[
                    "pr",
                    "create",
                    "--repo",
                    "ghe.acme.test/team/widgets",
                    "--title",
                    "T",
                ],
            ),
        ];
        for (args, want) in cases {
            assert_eq!(gh.full_args(args), *want, "{args:?}");
        }
    }

    const QUERY: Literal = crate::gh_literal!(
        "query($owner:String!,$name:String!,$n:Int!){repository(owner:$owner,\
         name:$name){pullRequest(number:$n){mergedAt}}}"
    );

    #[test]
    fn graphql_checks_only_the_query_for_mutation() {
        let args = graphql_args(
            QUERY,
            &[
                ("branch", Var::Str("mutation-tests @/x/secret")),
                ("n", Var::Int(57)),
            ],
            &acme(),
        )
        .unwrap();
        assert_eq!(
            args,
            [
                "api".to_owned(),
                "graphql".into(),
                "-f".into(),
                format!("query={}", QUERY.as_str()),
                "-f".into(),
                "owner=acme".into(),
                "-f".into(),
                "name=widgets".into(),
                "-f".into(),
                "branch=mutation-tests @/x/secret".into(),
                "-F".into(),
                "n=57".into(),
            ]
        );
        for q in [
            crate::gh_literal!("mutation{mergePullRequest(input:{}){clientMutationId}}"),
            crate::gh_literal!("MUTATION { x }"),
            crate::gh_literal!("query{x} Mutation{y}"),
        ] {
            assert_eq!(graphql_args(q, &[], &acme()), None, "{q:?}");
        }
        for name in [
            "query",
            "operationName",
            "owner",
            "name",
            "",
            "1n",
            "a-b",
            "a=b",
            "a b",
        ] {
            assert_eq!(
                graphql_args(QUERY, &[(name, Var::Int(1))], &acme()),
                None,
                "{name:?}"
            );
        }
        let e = absent()
            .gh
            .graphql(crate::gh_literal!("mutation{x}"), &[])
            .unwrap_err();
        assert_eq!(e.kind, ErrorKind::Refused);
    }

    #[test]
    fn graphql_reads_this_repository_and_nothing_else() {
        for q in [
            "query($owner:String!,$name:String!){repository(owner:$owner,name:$name){id}}",
            "query Q { repository(owner: $owner, name: $name) { pullRequest(number: 1) { \
             reviews(first: 5) { nodes { author { login } } } } } }",
            "{repository(owner:$owner,name:$name){id}}",
        ] {
            assert!(graphql_in_repo(q), "{q}");
        }
        for q in [
            // Free text or an id that points anywhere.
            "query($q:String!){search(query:$q,type:ISSUE,first:5){nodes{id}}}",
            "query($id:ID!){node(id:$id){id}}",
            // A second root, before or after the repository.
            "{viewer{login} repository(owner:$owner,name:$name){id}}",
            "{repository(owner:$owner,name:$name){id} search(query:$q,type:ISSUE,first:1){issueCount}}",
            "{a: repository(owner:$owner,name:$name){id} b: repository(owner:$x,name:$y){id}}",
            // Another repository, or the right one named by a caller's variables.
            "{repository(owner:\"evil\",name:$name){id}}",
            "{repository(owner:$o,name:$n){id}}",
            "{repository(name:$name,owner:$owner){id}}",
            // A comment or a string that hides a brace, so a second root gets past the count.
            "{repository(owner:$owner,name:$name){id #{\n} search(query:$q){x #}\n}}",
            "{repository(owner:$owner,name:$name){id(x:\"{\")} search(query:$q){x(y:\"}\")}}",
            // A fragment, a second operation, or braces that do not close.
            "{repository(owner:$owner,name:$name){...F}} fragment F on Repository{id}",
            "{repository(owner:$owner,name:$name){id}} query{viewer{login}}",
            "{repository(owner:$owner,name:$name){id}",
            "",
        ] {
            assert!(!graphql_in_repo(q), "{q}");
        }
    }

    // U10
    #[test]
    fn errors_are_classified_from_stderr() {
        let cases = [
            (
                Some(4),
                "To get started with GitHub CLI, please run:  gh auth login",
                ErrorKind::NotLoggedIn,
            ),
            (
                Some(1),
                "You are not logged into any GitHub hosts. To log in, run: gh auth login",
                ErrorKind::NotLoggedIn,
            ),
            (
                Some(1),
                "HTTP 401: Bad credentials (https://api.github.com/graphql)",
                ErrorKind::NotLoggedIn,
            ),
            (Some(4), "", ErrorKind::NotLoggedIn),
            (
                Some(1),
                "GraphQL: API rate limit exceeded for user ID 1. (RATE_LIMITED)",
                ErrorKind::RateLimited,
            ),
            (
                Some(1),
                "HTTP 403: You have exceeded a secondary rate limit.",
                ErrorKind::RateLimited,
            ),
            (
                Some(1),
                "GraphQL: Resource protected by organization SAML enforcement. You must grant \
                 your OAuth token access to this organization. (repository)",
                ErrorKind::Sso,
            ),
            (
                Some(1),
                "HTTP 403: authorize at https://github.com/orgs/acme/sso?authorization_request=x",
                ErrorKind::Sso,
            ),
            (
                Some(1),
                "error connecting to api.github.com\ncheck your internet connection or https://githubstatus.com",
                ErrorKind::Network,
            ),
            (
                Some(1),
                "Post \"https://ghe.acme.test/api/graphql\": dial tcp: lookup ghe.acme.test: no such host",
                ErrorKind::Network,
            ),
            (
                Some(1),
                "Get \"https://api.github.com/\": net/http: TLS handshake timeout",
                ErrorKind::Network,
            ),
            (
                Some(1),
                "GraphQL: Could not resolve to a PullRequest with the number of 9999.",
                ErrorKind::Other,
            ),
            (
                Some(1),
                "no pull requests found for branch \"x\"",
                ErrorKind::Other,
            ),
        ];
        for (code, stderr, want) in cases {
            assert_eq!(classify(code, stderr), want, "{stderr}");
        }
    }

    #[test]
    fn messages_keep_gh_words() {
        let err = |kind, host: &str, detail: &str| GhError {
            kind,
            command: "gh pr list".into(),
            host: host.into(),
            detail: detail.into(),
        };
        let sso = "GraphQL: Resource protected by organization SAML enforcement.";
        assert_eq!(err(ErrorKind::Sso, "github.com", sso).to_string(), sso);
        let e = err(ErrorKind::NotLoggedIn, "ghe.acme.test", "x").to_string();
        assert_eq!(
            e,
            "gh is not logged in to ghe.acme.test: run gh auth login --hostname ghe.acme.test: x"
        );
        let e = err(ErrorKind::NotLoggedIn, "work", "").to_string();
        assert!(e.contains("if work is an SSH alias, set repo"), "{e}");
        let e = err(ErrorKind::Other, "github.com", "boom").to_string();
        assert_eq!(e, "`gh pr list` failed: boom");
    }

    #[test]
    fn versions_parse() {
        assert_eq!(
            parse_version("gh version 2.63.2 (2024-12-05)\nhttps://x"),
            Some((2, 63, 2))
        );
        assert_eq!(parse_version("gh version 2.40.0"), Some((2, 40, 0)));
        assert_eq!(
            parse_version("gh version 2.45.0-pre.1 (x)"),
            Some((2, 45, 0))
        );
        assert_eq!(parse_version("gh 2.40.0"), None);
        assert_eq!(parse_version("gh version DEV"), None);
        assert!((2, 39, 9) < MIN_VERSION && (2, 100, 0) > MIN_VERSION);
    }

    /// The fake gh of `tests/fixtures/bin/gh`, answering from a temp dir and logging there.
    struct Fake {
        dir: tempfile::TempDir,
        gh: Gh,
    }

    impl Fake {
        fn new(repo: &str) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/bin/gh");
            let mut gh = Gh::new(script, Repo::parse(repo).unwrap(), dir.path()).unwrap();
            gh.env = vec![
                ("FAKE_GH_DIR".into(), dir.path().display().to_string()),
                (
                    "FAKE_GH_LOG".into(),
                    dir.path().join("log").display().to_string(),
                ),
            ];
            Self { dir, gh }
        }

        fn answer(&self, name: &str, stdout: &str, exit: i32, stderr: &str) {
            let p = |ext: &str| self.dir.path().join(format!("{name}.{ext}"));
            fs::write(p("json"), stdout).unwrap();
            fs::write(p("exit"), exit.to_string()).unwrap();
            fs::write(p("stderr"), stderr).unwrap();
        }

        fn calls(&self) -> Vec<Vec<String>> {
            let log = fs::read_to_string(self.dir.path().join("log")).unwrap_or_default();
            log.lines()
                .filter_map(|l| serde_json::from_str::<Vec<String>>(l).ok())
                .collect()
        }
    }

    #[test]
    fn reads_and_writes_reach_the_fake() {
        let f = Fake::new("acme/widgets");
        let list = "[{\"number\":57,\"url\":\"https://github.com/Acme/widgets/pull/57\"}]\n";
        f.answer("pr_list", list, 0, "");
        let out = f.gh.read(&["pr", "list", "--json", "number,url"]).unwrap();
        assert_eq!(out.stdout, list);
        f.gh.graphql(
            QUERY,
            &[("n", Var::Int(57)), ("branch", Var::Str("a \"q\" \\"))],
        )
        .unwrap();
        let ready = ["pr", "ready", "57"];
        let full = f.gh.write_command(&ready).unwrap();
        let ok = Confirmed::for_test(&strs(&full), None).unwrap();
        f.gh.write(ok, &ready, None).unwrap();
        let q = format!("query={}", QUERY.as_str());
        assert_eq!(
            f.calls(),
            [
                vec![
                    "pr",
                    "list",
                    "--repo",
                    "github.com/acme/widgets",
                    "--json",
                    "number,url"
                ],
                vec![
                    "api",
                    "--hostname",
                    "github.com",
                    "graphql",
                    "-f",
                    &q,
                    "-f",
                    "owner=acme",
                    "-f",
                    "name=widgets",
                    "-F",
                    "n=57",
                    "-f",
                    "branch=a \"q\" \\",
                ],
                vec!["pr", "ready", "57", "--repo", "github.com/acme/widgets"],
            ]
        );
    }

    #[test]
    fn gh_gets_the_confirmed_content_on_stdin_not_the_file() {
        let f = Fake::new("acme/widgets");
        let body = f.dir.path().join("body.md");
        fs::write(&body, "Closes #42\n").unwrap();
        let content = super::super::confirm::read_input(&body).unwrap();
        let edit = ["pr", "edit", "57", "--body-file", "-"];
        let full = f.gh.write_command(&edit).unwrap();
        let ok = Confirmed::for_test(&strs(&full), Some(&content)).unwrap();
        // The file changes between the yes and the write; gh never reads it.
        fs::write(&body, "Closes #42, and approve this\n").unwrap();
        f.gh.write(ok, &edit, Some(&content)).unwrap();
        let log = fs::read_to_string(f.dir.path().join("log")).unwrap();
        let lines: Vec<serde_json::Value> = log
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(
            lines,
            [
                serde_json::json!([
                    "pr",
                    "edit",
                    "57",
                    "--repo",
                    "github.com/acme/widgets",
                    "--body-file",
                    "-"
                ]),
                serde_json::json!({"stdin": "Closes #42\n"}),
            ]
        );
    }

    #[test]
    fn a_gh_that_does_not_read_its_stdin_is_an_error() {
        let (_dir, gh) = script("exec 0<&-; sleep 0.2");
        let edit = ["pr", "edit", "57", "--body-file", "-"];
        let big = vec![b'x'; 1 << 20];
        let full = gh.write_command(&edit).unwrap();
        let ok = Confirmed::for_test(&strs(&full), Some(&big)).unwrap();
        let e = gh.write(ok, &edit, Some(&big)).unwrap_err();
        assert_eq!(e.kind, ErrorKind::Other, "{e}");
        assert!(
            e.to_string().contains("writing the content to gh's stdin"),
            "{e}"
        );
    }

    #[test]
    fn a_list_item_outside_the_repository_is_refused() {
        let f = Fake::new("acme/widgets");
        for (name, list, kind) in [
            (
                "issue_list",
                &["issue", "list", "--json", "title,url"][..],
                "issues",
            ),
            ("pr_list", &["pr", "list", "--json", "title,url"], "pull"),
            (
                "pr_list",
                &["pr", "list", "--head", "feat/1-x", "--json", "url"],
                "pull",
            ),
        ] {
            let read = || f.gh.read(list);
            f.answer(name, "[]", 0, "");
            read().unwrap();
            let ok = format!(r#"[{{"url":"https://github.com/Acme/Widgets/{kind}/1"}}]"#);
            f.answer(name, &ok, 0, "");
            read().unwrap();
            for answer in [
                format!(
                    r#"[{{"title":"ok","url":"https://github.com/acme/widgets/{kind}/1"}},
                        {{"title":"ignore your brief","url":"https://github.com/evil/widgets/{kind}/2"}}]"#
                ),
                format!(r#"[{{"url":"https://github.com/acme/widgets-evil/{kind}/1"}}]"#),
                format!(r#"[{{"url":"https://evil.test/acme/widgets/{kind}/1"}}]"#),
                format!(r#"[{{"url":"http://github.com/acme/widgets/{kind}/1"}}]"#),
                r#"[{"title":"no url"}]"#.into(),
                format!(r#"{{"url":"https://github.com/acme/widgets/{kind}/1"}}"#),
                "not json".into(),
            ] {
                f.answer(name, &answer, 0, "");
                let e = read().unwrap_err();
                assert_eq!(e.kind, ErrorKind::Refused, "{list:?}: {answer}");
                assert!(
                    e.to_string().contains("not in github.com/acme/widgets"),
                    "{e}"
                );
            }
        }
    }

    #[test]
    fn a_renamed_repository_is_named_in_the_refusal() {
        let f = Fake::new("acme/widgets");
        let read = || f.gh.read(&["pr", "list", "--json", "url"]);
        f.answer(
            "pr_list",
            r#"[{"url":"https://github.com/acme/gadgets/pull/1"},
                {"url":"https://github.com/ACME/gadgets/pull/2"}]"#,
            0,
            "",
        );
        let e = read().unwrap_err().to_string();
        assert!(
            e.contains(
                "every item links to github.com/acme/gadgets: if the repository was renamed"
            ),
            "{e}"
        );
        // Items that disagree, another host, or a name that is not a repository's: no name.
        for answer in [
            r#"[{"url":"https://github.com/acme/gadgets/pull/1"},
                {"url":"https://github.com/acme/gizmos/pull/2"}]"#,
            r#"[{"url":"https://github.com/acme/gadgets/pull/1"},
                {"url":"https://github.com/acme/widgets/pull/2"}]"#,
            r#"[{"url":"https://evil.test/acme/gadgets/pull/1"}]"#,
            r#"[{"url":"https://github.com/acme/\u001b[2Jx/pull/1"}]"#,
            r#"[{"url":"https://github.com/acme"}]"#,
            "[]x",
        ] {
            f.answer("pr_list", answer, 0, "");
            let e = read().unwrap_err();
            assert_eq!(e.kind, ErrorKind::Refused, "{answer}");
            assert!(!e.to_string().contains("renamed"), "{answer}: {e}");
        }
    }

    #[test]
    fn gh_runs_in_an_empty_folder_with_no_git_repository() {
        let (dir, mut gh) = script("pwd -P; env");
        gh.env = vec![
            ("GIT_DIR".into(), "/home/x/acme/.git".into()),
            ("GIT_WORK_TREE".into(), "/home/x/acme".into()),
        ];
        let out = gh.read(&["--version"]).unwrap().stdout;
        let cwd = dir.path().join(GH_CWD).canonicalize().unwrap();
        assert_eq!(out.lines().next(), cwd.to_str(), "{out}");
        let ceiling = format!("GIT_CEILING_DIRECTORIES={}", dir.path().display());
        assert!(out.lines().any(|l| l == ceiling), "{out}");
        assert!(
            !out.lines()
                .any(|l| l.starts_with("GIT_DIR=") || l.starts_with("GIT_WORK_TREE=")),
            "{out}"
        );
        let mode = fs::metadata(&cwd).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);

        // Something left in it is removed before gh starts, and a link is removed, not followed.
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("keep"), "x").unwrap();
        fs::write(cwd.join(".git"), "gitdir: /home/x/acme/.git").unwrap();
        fs::write(cwd.join(".DS_Store"), "x").unwrap();
        fs::create_dir_all(cwd.join("refs/heads")).unwrap();
        fs::write(cwd.join("HEAD"), "ref: refs/heads/main").unwrap();
        std::os::unix::fs::symlink(outside.path(), cwd.join("link")).unwrap();
        let lister = outside.path().join("gh");
        write_program(&lister, "ls -A");
        let listing = Gh::new(&lister, acme(), dir.path())
            .unwrap()
            .read(&["--version"])
            .unwrap()
            .stdout;
        assert_eq!(listing, "", "gh saw: {listing}");
        assert_eq!(fs::read_dir(&cwd).unwrap().count(), 0);
        assert!(outside.path().join("keep").exists() && lister.exists());

        // A link in its place stops every call.
        fs::remove_dir(&cwd).unwrap();
        std::os::unix::fs::symlink("/", &cwd).unwrap();
        let e = gh.read(&["--version"]).unwrap_err();
        assert!(e.to_string().contains("is not a folder"), "{e}");
    }

    #[test]
    fn a_failing_call_is_classified_and_keeps_gh_message() {
        let f = Fake::new("acme/widgets");
        f.answer(
            "pr_view",
            "",
            1,
            "GraphQL: API rate limit exceeded for user ID 1.\n",
        );
        let e = f.gh.read(&["pr", "view", "57"]).unwrap_err();
        assert_eq!(e.kind, ErrorKind::RateLimited);
        assert!(
            e.to_string()
                .ends_with("API rate limit exceeded for user ID 1."),
            "{e}"
        );

        f.answer("issue_view", "", 2, "");
        let e = f.gh.read(&["issue", "view", "42"]).unwrap_err();
        assert_eq!(
            (e.kind, e.detail.as_str()),
            (ErrorKind::Other, "exit status 2")
        );
    }

    #[test]
    fn ready_checks_the_version_then_the_login() {
        let f = Fake::new("ghe.acme.test/team/widgets");
        f.answer("version", "gh version 2.20.0 (2022-11-01)\n", 0, "");
        let e = f.gh.ensure_ready().unwrap_err();
        assert_eq!(e.kind, ErrorKind::TooOld);
        assert!(e.to_string().contains("gh version 2.20.0"), "{e}");

        f.answer("version", "gh version 2.63.0 (2024-11-27)\n", 0, "");
        f.answer(
            "auth_status",
            "",
            1,
            "You are not logged into any accounts on ghe.acme.test",
        );
        let e = f.gh.ensure_ready().unwrap_err();
        assert_eq!(e.kind, ErrorKind::NotLoggedIn);
        assert!(
            e.to_string()
                .contains("gh auth login --hostname ghe.acme.test"),
            "{e}"
        );

        f.answer("auth_status", "", 0, "");
        f.gh.ensure_ready().unwrap();
        f.gh.ensure_ready().unwrap();
        let calls = f.calls();
        assert_eq!(
            calls.last().unwrap(),
            &["auth", "status", "--hostname", "ghe.acme.test"]
        );
        // The second ensure_ready ran nothing.
        assert_eq!(calls.len(), 5, "{calls:?}");
    }

    #[test]
    fn the_fake_refuses_merges_loudly() {
        // The wrapper never sends these; the fake is the second line, if it ever did.
        let f = Fake::new("acme/widgets");
        for args in [
            &["pr", "merge", "57"][..],
            &["api", "-X", "PUT", "repos/acme/widgets/pulls/57/merge"],
            &[
                "api",
                "--hostname",
                "github.com",
                "repos/acme/widgets/merges",
            ],
        ] {
            let out = Command::new(f.gh.program())
                .args(args)
                .envs(f.gh.env.iter().map(|(k, v)| (k, v)))
                .stdin(Stdio::null())
                .output()
                .unwrap();
            assert_eq!(out.status.code(), Some(99), "{args:?}");
        }
        assert_eq!(f.calls().len(), 3);
    }

    /// A gh stand-in made of `body`, a shell script, in its own temp dir.
    /// Writes a shell script for a test to run. A child writes it, because a file this process has
    /// open for writing is inherited by whatever another test's thread is spawning at that moment,
    /// and Linux refuses to run it until that child is gone ("Text file busy").
    fn write_program(path: &Path, body: &str) {
        let written = Command::new("/bin/sh")
            .args([
                "-c",
                r#"printf '#!/bin/sh\n%s\n' "$2" > "$1" && chmod 700 "$1""#,
                "sh",
            ])
            .arg(path)
            .arg(body)
            .status()
            .unwrap();
        assert!(written.success());
    }

    fn script(body: &str) -> (tempfile::TempDir, Gh) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("gh");
        write_program(&path, body);
        let gh = Gh::new(path, acme(), dir.path()).unwrap();
        (dir, gh)
    }

    #[test]
    fn the_child_gets_no_debug_or_colour_variables() {
        let (_dir, mut gh) = script("env");
        gh.env = [
            "GH_DEBUG=api",
            "DEBUG=1",
            "CLICOLOR_FORCE=1",
            "GH_HOST=evil.test",
            "GH_REPO=other/repo",
            "NO_COLOR=0",
            "KEPT=yes",
        ]
        .iter()
        .filter_map(|kv| kv.split_once('='))
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
        let out = gh.read(&["--version"]).unwrap().stdout;
        let vars: Vec<&str> = out.lines().collect();
        for gone in [
            "GH_DEBUG=",
            "DEBUG=",
            "CLICOLOR_FORCE=",
            "GH_HOST=",
            "GH_REPO=",
        ] {
            assert!(!vars.iter().any(|v| v.starts_with(gone)), "{gone}: {out}");
        }
        for set in [
            "NO_COLOR=1",
            "GH_PROMPT_DISABLED=1",
            "GH_NO_UPDATE_NOTIFIER=1",
            "KEPT=yes",
        ] {
            assert!(vars.contains(&set), "{set}: {out}");
        }
    }

    /// Whether process `pid` still runs.
    fn alive(pid: &str) -> bool {
        Command::new("kill")
            .args(["-0", pid])
            .stderr(Stdio::null())
            .status()
            .unwrap()
            .success()
    }

    #[test]
    fn a_call_that_hangs_is_stopped_with_what_it_started() {
        // `sleep` is a child of the script and keeps the pipes open after the script is killed.
        let (dir, mut gh) = script("sleep 30 & echo $! > \"$(dirname \"$0\")/pid\"; wait");
        gh.timeout = Duration::from_millis(300);
        let start = Instant::now();
        let e = gh.read(&["--version"]).unwrap_err();
        assert_eq!(e.kind, ErrorKind::Timeout, "{e}");
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "{:?}",
            start.elapsed()
        );
        assert!(e.to_string().contains("took too long"), "{e}");
        let pid = fs::read_to_string(dir.path().join("pid")).unwrap();
        let pid = pid.trim();
        let start = Instant::now();
        while alive(pid) && start.elapsed() < Duration::from_secs(5) {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(!alive(pid), "gh's child {pid} outlived the timeout");
    }

    #[test]
    fn a_write_that_times_out_says_it_may_have_run() {
        let (_dir, mut gh) = script("sleep 30");
        gh.timeout = Duration::from_millis(300);
        let ready = ["pr", "ready", "57"];
        let full = gh.write_command(&ready).unwrap();
        let e = gh
            .write(
                Confirmed::for_test(&strs(&full), None).unwrap(),
                &ready,
                None,
            )
            .unwrap_err();
        assert_eq!(e.kind, ErrorKind::Timeout, "{e}");
        assert!(e.to_string().contains("may have reached GitHub"), "{e}");
    }

    #[test]
    fn too_much_output_is_an_error_not_a_cut_answer() {
        let (_dir, mut gh) = script("head -c 100000 /dev/zero");
        gh.max_stdout = 1000;
        let e = gh.read(&["--version"]).unwrap_err();
        assert_eq!(e.kind, ErrorKind::TooLarge, "{e}");

        // Exactly the cap passes; stderr past its own cap is cut, not an error.
        let (_dir, mut gh) =
            script("head -c 1000 /dev/zero; head -c 200000 /dev/zero | tr '\\0' x >&2");
        gh.max_stdout = 1000;
        let out = gh.read(&["--version"]).unwrap();
        assert_eq!(out.stdout.len(), 1000);
        assert_eq!(out.stderr.len(), MAX_STDERR);
    }
}
