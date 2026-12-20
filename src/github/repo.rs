//! Which GitHub repository a workspace works on: `[github] repo` wins, else the clone's remote,
//! and both set but different is an error (`docs/design/github.md` 2.2).

use std::fmt;
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::config::GithubConfig;

/// The host used when a `repo` value names none.
pub const DEFAULT_HOST: &str = "github.com";

/// `HOST/OWNER/NAME`. The host is kept lowercase; owner and name keep the case they were written
/// in, and compare without it, as GitHub does.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(try_from = "String", into = "String")]
pub struct Repo {
    host: String,
    owner: String,
    name: String,
}

impl Repo {
    pub fn new(host: &str, owner: &str, name: &str) -> Result<Self> {
        check_host(host)?;
        check_owner(owner)?;
        check_name(name)?;
        Ok(Self {
            host: host.to_ascii_lowercase(),
            owner: owner.into(),
            name: name.into(),
        })
    }

    /// `[HOST/]OWNER/NAME`, the form of `[github] repo` and of gh's `--repo`.
    pub fn parse(spec: &str) -> Result<Self> {
        let parts: Vec<&str> = spec.split('/').collect();
        match parts[..] {
            [owner, name] => Self::new(DEFAULT_HOST, owner, name),
            [host, owner, name] => Self::new(host, owner, name),
            _ => Err(anyhow::anyhow!("expected OWNER/NAME or HOST/OWNER/NAME")),
        }
        .with_context(|| format!("repo {spec:?}"))
    }

    pub fn host(&self) -> &str {
        &self.host
    }

    pub fn owner(&self) -> &str {
        &self.owner
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// Same host, owner and name, ignoring case.
    pub fn same(&self, other: &Self) -> bool {
        self.host == other.host && self.same_path(other)
    }

    fn same_path(&self, other: &Self) -> bool {
        self.owner.eq_ignore_ascii_case(&other.owner) && self.name.eq_ignore_ascii_case(&other.name)
    }
}

/// `HOST/OWNER/NAME`, always with the host, so gh never falls back to `GH_HOST` or its default.
impl fmt::Display for Repo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}/{}", self.host, self.owner, self.name)
    }
}

impl TryFrom<String> for Repo {
    type Error = anyhow::Error;

    fn try_from(s: String) -> Result<Self> {
        Self::parse(&s)
    }
}

impl From<Repo> for String {
    fn from(r: Repo) -> Self {
        r.to_string()
    }
}

/// What a remote URL points at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Remote {
    /// `https://HOST/OWNER/NAME`: the host is the real one.
    Https(Repo),
    /// `ssh://` or `git@HOST:`: the host is whatever `~/.ssh/config` makes of it, possibly an
    /// alias or `ssh.github.com`, so only owner and name say which repository it is.
    Ssh(Repo),
    /// A path or `file://`: not hosted anywhere, so it names no GitHub repository.
    Local,
}

impl Remote {
    pub fn repo(&self) -> Option<&Repo> {
        match self {
            Self::Https(r) | Self::Ssh(r) => Some(r),
            Self::Local => None,
        }
    }
}

/// Parses `https://HOST(:port)/OWNER/NAME(.git)`, `ssh://(user@)HOST(:port)/OWNER/NAME(.git)` and
/// `user@HOST:OWNER/NAME(.git)`. A port is dropped: gh names hosts without one.
pub fn parse_remote_url(url: &str) -> Result<Remote> {
    parse_url(url).with_context(|| format!("remote URL {:?}", redact(url)))
}

fn parse_url(url: &str) -> Result<Remote> {
    let url = url.trim();
    if let Some((scheme, rest)) = url.split_once("://") {
        let scheme = scheme.to_ascii_lowercase();
        if scheme == "file" {
            return Ok(Remote::Local);
        }
        let (authority, path) = rest
            .split_once('/')
            .context("no OWNER/NAME after the host")?;
        // Userinfo can hold a token (`https://x:TOKEN@host/…`): it is dropped, never kept.
        let host_port = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
        let repo = owner_name(strip_port(host_port)?, path)?;
        return match scheme.as_str() {
            "https" | "http" => Ok(Remote::Https(repo)),
            "ssh" | "git+ssh" => Ok(Remote::Ssh(repo)),
            other => bail!("the {other}:// scheme is not supported"),
        };
    }
    if url.starts_with('/') || url.starts_with('.') || !url.contains(':') {
        return Ok(Remote::Local);
    }
    // scp-like: `[user@]HOST:OWNER/NAME`. A `/` before the `:` makes it a local path to git.
    let (before_colon, _) = url.split_once(':').context("no ':' after the host")?;
    if before_colon.contains('/') {
        return Ok(Remote::Local);
    }
    // The user part goes first, up to the last `@`, so a `user:TOKEN@` never lands in the path
    // an error would show.
    let after_user = url.rsplit_once('@').map_or(url, |(_, rest)| rest);
    let (host, path) = after_user
        .split_once(':')
        .context("no ':' after the host")?;
    Ok(Remote::Ssh(owner_name(host, path)?))
}

fn strip_port(host_port: &str) -> Result<&str> {
    match host_port.rsplit_once(':') {
        Some((host, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => {
            Ok(host)
        }
        Some(_) => bail!("{host_port:?} is not HOST or HOST:PORT"),
        None => Ok(host_port),
    }
}

fn owner_name(host: &str, path: &str) -> Result<Repo> {
    let path = path.trim_end_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    match path.split('/').collect::<Vec<_>>()[..] {
        [owner, name] => Repo::new(host, owner, name),
        _ => bail!("the path {path:?} is not OWNER/NAME"),
    }
}

/// The URL with any userinfo (`user:TOKEN@`) replaced by `***@`, so an error never repeats a
/// token: in `scheme://` URLs, whether or not a path follows, and in scp-like ones.
fn redact(url: &str) -> String {
    let (prefix, rest) = match url.split_once("://") {
        Some((scheme, rest)) => (format!("{scheme}://"), rest),
        None => (String::new(), url),
    };
    let end = if prefix.is_empty() {
        rest.len()
    } else {
        rest.find(['/', '?', '#']).unwrap_or(rest.len())
    };
    match rest[..end].rfind('@') {
        Some(at) => format!("{prefix}***{}", &rest[at..]),
        None => url.into(),
    }
}

/// Picks the repository from the config's `repo` and the remote. Pure: [`resolve`] reads the
/// remote and calls it.
pub fn reconcile(configured: Option<&Repo>, remote: &Remote, remote_name: &str) -> Result<Repo> {
    match (configured, remote) {
        (Some(c), Remote::Https(r)) if !c.same(r) => mismatch(c, r, remote_name),
        (Some(c), Remote::Ssh(r)) if !c.same_path(r) => mismatch(c, r, remote_name),
        (Some(c), _) => Ok(c.clone()),
        (None, Remote::Https(r) | Remote::Ssh(r)) => Ok(r.clone()),
        (None, Remote::Local) => bail!(
            "the remote {remote_name:?} is not on a GitHub host: \
             set repo = \"OWNER/NAME\" in [github]"
        ),
    }
}

fn mismatch(configured: &Repo, remote: &Repo, remote_name: &str) -> Result<Repo> {
    bail!(
        "[github] repo is {configured} but the remote {remote_name:?} is {remote}: \
         fix one of them, pitwall pushes to the remote and opens PRs on the repo"
    )
}

/// The workspace's repository: reads the clone's remote with git and reconciles it with
/// `[github] repo`. The remote must exist, since every fetch and push goes through it.
pub fn resolve(cfg: &GithubConfig) -> Result<Repo> {
    let url = remote_url(&cfg.clone, &cfg.remote)?;
    reconcile(cfg.repo.as_ref(), &parse_remote_url(&url)?, &cfg.remote)
}

fn remote_url(clone: &Path, remote: &str) -> Result<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(clone)
        .args(["remote", "get-url", "--", remote])
        .output()
        .context("running git: is it installed?")?;
    if !out.status.success() {
        bail!(
            "git cannot read the remote {remote:?} of {}: {}",
            clone.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

fn check_host(host: &str) -> Result<()> {
    let ok = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '.';
    if host.is_empty() || host.starts_with(['-', '.']) || !host.chars().all(ok) {
        bail!("{host:?} is not a host name");
    }
    Ok(())
}

/// GitHub logins: letters, digits and single hyphens, not at either end.
fn check_owner(owner: &str) -> Result<()> {
    let ok = |c: char| c.is_ascii_alphanumeric() || c == '-';
    if owner.is_empty() || owner.starts_with('-') || !owner.chars().all(ok) {
        bail!("{owner:?} is not a GitHub owner");
    }
    Ok(())
}

/// Repository names: letters, digits, `-`, `_` and `.`, never `.` or `..`.
fn check_name(name: &str) -> Result<()> {
    let ok = |c: char| c.is_ascii_alphanumeric() || "-_.".contains(c);
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.starts_with('-')
        || !name.chars().all(ok)
    {
        bail!("{name:?} is not a repository name");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo(host: &str, owner: &str, name: &str) -> Repo {
        Repo::new(host, owner, name).unwrap()
    }

    fn https(host: &str, owner: &str, name: &str) -> Remote {
        Remote::Https(repo(host, owner, name))
    }

    fn ssh(host: &str, owner: &str, name: &str) -> Remote {
        Remote::Ssh(repo(host, owner, name))
    }

    // U1
    #[test]
    fn remote_urls_parse() {
        let cases = [
            (
                "https://github.com/acme/widgets",
                https("github.com", "acme", "widgets"),
            ),
            (
                "https://github.com/acme/widgets.git",
                https("github.com", "acme", "widgets"),
            ),
            (
                "https://github.com/acme/widgets/",
                https("github.com", "acme", "widgets"),
            ),
            (
                "https://GitHub.com/Acme/Widgets",
                https("github.com", "Acme", "Widgets"),
            ),
            (
                "https://ghe.acme.test/team/widgets.git",
                https("ghe.acme.test", "team", "widgets"),
            ),
            (
                "https://ghe.acme.test:8443/team/w.v2",
                https("ghe.acme.test", "team", "w.v2"),
            ),
            (
                "http://ghe.acme.test/team/widgets",
                https("ghe.acme.test", "team", "widgets"),
            ),
            (
                "ssh://git@github.com/acme/widgets.git",
                ssh("github.com", "acme", "widgets"),
            ),
            (
                "ssh://git@ssh.github.com:443/acme/widgets",
                ssh("ssh.github.com", "acme", "widgets"),
            ),
            (
                "ssh://ghe.acme.test/team/widgets",
                ssh("ghe.acme.test", "team", "widgets"),
            ),
            (
                "git@github.com:acme/widgets.git",
                ssh("github.com", "acme", "widgets"),
            ),
            (
                "git@github.com:acme/widgets",
                ssh("github.com", "acme", "widgets"),
            ),
            (
                "git@ghe.acme.test:team/my_repo.git",
                ssh("ghe.acme.test", "team", "my_repo"),
            ),
            (
                "github.com:acme/widgets",
                ssh("github.com", "acme", "widgets"),
            ),
            // An SSH alias gives a host that is not a GitHub host: it parses, and the auth check
            // for that host is what fails.
            ("git@work:acme/widgets", ssh("work", "acme", "widgets")),
            ("/home/x/remotes/widgets.git", Remote::Local),
            ("../widgets.git", Remote::Local),
            ("file:///home/x/remotes/widgets.git", Remote::Local),
            ("./a:b/c", Remote::Local),
        ];
        for (url, want) in cases {
            assert_eq!(parse_remote_url(url).unwrap(), want, "{url}");
        }
    }

    #[test]
    fn bad_remote_urls_are_errors() {
        for url in [
            "https://github.com/acme",
            "https://github.com/acme/widgets/tree/main",
            "https://github.com:x/acme/widgets",
            "ftp://github.com/acme/widgets",
            "git@github.com:acme",
            "git@github.com:-x/widgets",
            "git@github.com:acme/..",
            "https://github.com/acme/wid gets",
        ] {
            assert!(parse_remote_url(url).is_err(), "{url}");
        }
    }

    #[test]
    fn a_token_in_a_url_never_reaches_the_error() {
        for url in [
            "https://x-access-token:ghp_secret@github.com/acme",
            "https://x:ghp_secret@github.com",
            "https://x:ghp_secret@github.com?x=1",
            "https://x:ghp_secret@github.com:bad/acme/widgets",
            "ssh://git:ghp_secret@github.com",
            "x:ghp_secret@github.com:acme",
        ] {
            let e = format!("{:#}", parse_remote_url(url).unwrap_err());
            assert!(!e.contains("ghp_secret"), "{url}: {e}");
            assert!(e.contains("***@github.com"), "{url}: {e}");
        }
        assert_eq!(redact("git@github.com:acme"), "***@github.com:acme");
        assert_eq!(redact("https://github.com/a@b"), "https://github.com/a@b");
        let ok = parse_remote_url("https://x:ghp_secret@github.com/acme/widgets").unwrap();
        assert_eq!(ok, https("github.com", "acme", "widgets"));
    }

    #[test]
    fn repo_specs_parse_and_print_with_the_host() {
        assert_eq!(
            Repo::parse("acme/widgets").unwrap().to_string(),
            "github.com/acme/widgets"
        );
        let r = Repo::parse("GHE.acme.test/team/widgets").unwrap();
        assert_eq!(
            (r.host(), r.owner(), r.name()),
            ("ghe.acme.test", "team", "widgets")
        );
        for bad in [
            "widgets",
            "a/b/c/d",
            "/widgets",
            "acme/",
            "-acme/widgets",
            "acme/w s",
        ] {
            let e = format!("{:#}", Repo::parse(bad).unwrap_err());
            assert!(e.contains(&format!("{bad:?}")), "{e}");
        }
    }

    // U2
    #[test]
    fn config_only_and_remote_only() {
        let c = repo("github.com", "acme", "widgets");
        assert_eq!(reconcile(Some(&c), &Remote::Local, "origin").unwrap(), c);
        let r = https("ghe.acme.test", "team", "widgets");
        assert_eq!(
            reconcile(None, &r, "origin").unwrap(),
            repo("ghe.acme.test", "team", "widgets")
        );
        let e = reconcile(None, &Remote::Local, "origin")
            .unwrap_err()
            .to_string();
        assert!(e.contains("set repo"), "{e}");
    }

    #[test]
    fn equal_ignoring_case_uses_the_config() {
        let c = repo("github.com", "Acme", "Widgets");
        let got = reconcile(Some(&c), &https("GITHUB.com", "acme", "widgets"), "origin").unwrap();
        assert_eq!(got.to_string(), "github.com/Acme/Widgets");
    }

    #[test]
    fn different_is_an_error_naming_both() {
        let c = repo("github.com", "acme", "widgets");
        for remote in [
            https("github.com", "acme", "gadgets"),
            https("github.com", "fork", "widgets"),
            https("ghe.acme.test", "acme", "widgets"),
            ssh("work", "fork", "widgets"),
        ] {
            let e = reconcile(Some(&c), &remote, "origin")
                .unwrap_err()
                .to_string();
            let other = remote.repo().unwrap().to_string();
            assert!(
                e.contains("github.com/acme/widgets") && e.contains(&other),
                "{e}"
            );
            assert!(e.contains("\"origin\""), "{e}");
        }
    }

    #[test]
    fn an_ssh_alias_is_resolved_by_the_config() {
        let c = repo("github.com", "acme", "widgets");
        let got = reconcile(Some(&c), &ssh("work", "acme", "widgets"), "origin").unwrap();
        assert_eq!(got, c);
    }

    #[test]
    fn resolve_reads_the_clone_remote() {
        let t = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let ok = Command::new("git")
                .arg("-C")
                .arg(t.path())
                .args(args)
                .status()
                .unwrap();
            assert!(ok.success(), "{args:?}");
        };
        git(&["init", "-q"]);
        git(&["remote", "add", "origin", "git@github.com:acme/widgets.git"]);
        let mut cfg = GithubConfig::new(t.path().into());
        assert_eq!(
            resolve(&cfg).unwrap(),
            repo("github.com", "acme", "widgets")
        );

        cfg.repo = Some(repo("github.com", "acme", "gadgets"));
        assert!(resolve(&cfg).unwrap_err().to_string().contains("gadgets"));

        cfg.remote = "upstream".into();
        let e = format!("{:#}", resolve(&cfg).unwrap_err());
        assert!(e.contains("\"upstream\""), "{e}");
    }
}
