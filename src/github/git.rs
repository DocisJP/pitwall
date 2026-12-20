//! The only place that runs `git` for the GitHub features. Every call turns off what a
//! repository's own config could make git run (hooks, fsmonitor, a pager), caps what git prints,
//! and keeps git's message in the error. The clone's config is shared with every agent's worktree,
//! so an agent can write it: it is data, never a choice of program.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::io::{self, Read};
use std::os::unix::ffi::OsStringExt;
use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};

use crate::github::diff::printable;

/// More output than this is refused rather than held in memory.
pub const MAX_OUTPUT_BYTES: usize = 64 << 20;
const MAX_STDERR_BYTES: usize = 64 << 10;

pub(crate) fn check_sha(s: &str) -> Result<()> {
    if !(4..=64).contains(&s.len()) || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("{:?} is not a commit id", printable(s));
    }
    Ok(())
}

pub(crate) fn check_branch(b: &str) -> Result<()> {
    if b.is_empty()
        || b.starts_with('-')
        || b.contains("..")
        || b.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        bail!("{:?} is not a branch name", printable(b));
    }
    Ok(())
}

/// The first 7 characters, for messages.
pub(crate) fn short(sha: &str) -> &str {
    sha.get(..7).unwrap_or(sha)
}

/// The commit `rev` names, in full.
pub(crate) fn rev_parse(dir: &Path, rev: &str) -> Result<String> {
    let spec = format!("{rev}^{{commit}}");
    let out = git(
        dir,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            &spec,
        ],
    )?;
    let sha = String::from_utf8_lossy(&out).trim().to_owned();
    check_sha(&sha)?;
    Ok(sha)
}

pub(crate) fn has_commit(dir: &Path, sha: &str) -> Result<bool> {
    let spec = format!("{sha}^{{commit}}");
    match git(dir, &["cat-file", "-e", "--end-of-options", &spec]) {
        Ok(_) => Ok(true),
        Err(e) if e.downcast_ref::<GitFailed>().is_some() => Ok(false),
        Err(e) => Err(e),
    }
}

/// A read into pitwall's own ref namespace: no tags, no FETCH_HEAD, no prompt.
pub(crate) fn fetch(dir: &Path, remote: &str, spec: &str) -> Result<()> {
    check_fetch_config(dir)?;
    git(
        dir,
        &[
            "fetch",
            "--quiet",
            "--no-tags",
            "--no-write-fetch-head",
            "--no-recurse-submodules",
            "--end-of-options",
            remote,
            spec,
        ],
    )
    .map(drop)
}

/// Refuses to fetch when the clone's own config (shared with every agent's worktree, so
/// writable by an agent) sets a key that makes a fetch run a program. The user's global and
/// system config are trusted and may set the same keys.
pub(crate) fn check_fetch_config(dir: &Path) -> Result<()> {
    let out = git(
        dir,
        &["config", "--show-scope", "--includes", "--null", "--list"],
    )?;
    let mut fields = out.split(|b| *b == 0);
    let mut found = BTreeSet::new();
    while let (Some(scope), Some(entry)) = (fields.next(), fields.next()) {
        if !matches!(scope, b"local" | b"worktree") {
            continue;
        }
        let key = entry.split(|b| *b == b'\n').next().unwrap_or_default();
        let key = String::from_utf8_lossy(key).to_ascii_lowercase();
        if runs_program_on_fetch(&key) {
            found.insert(printable(&key).into_owned());
        }
    }
    if !found.is_empty() {
        let keys: Vec<String> = found.into_iter().collect();
        bail!(
            "{} sets {} in its own config, which would run a program on fetch: an agent's \
             worktree can write it. Move the setting to your global config if you meant it.",
            printable(&dir.display().to_string()),
            keys.join(", ")
        );
    }
    Ok(())
}

/// Config keys (lowercased, as git lists them) that choose a program a fetch runs, or a
/// transport or URL rewrite that can.
pub(crate) fn runs_program_on_fetch(key: &str) -> bool {
    let last = key.rsplit('.').next().unwrap_or_default();
    matches!(
        key,
        "core.sshcommand"
            | "core.gitproxy"
            | "core.askpass"
            | "core.alternaterefscommand"
            | "credential.helper"
    ) || (key.starts_with("credential.") && last == "helper")
        || (key.starts_with("protocol.") && last == "allow")
        || (key.starts_with("url.") && matches!(last, "insteadof" | "pushinsteadof"))
        || (key.starts_with("remote.") && matches!(last, "uploadpack" | "receivepack" | "vcs"))
}

/// git exited with a failure status; the message holds its stderr.
#[derive(Debug)]
pub(crate) struct GitFailed(String);

impl std::fmt::Display for GitFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for GitFailed {}

/// Runs a git read in `dir` with hooks and fsmonitor off (both run programs the repository
/// chooses) and paths unquoted where git allows. Stdout is capped at [`MAX_OUTPUT_BYTES`].
pub(crate) fn git(dir: &Path, args: &[&str]) -> Result<Vec<u8>> {
    git_with(dir, &[], args)
}

/// Config entries that turn off every filter driver the repository's config defines. Comparing
/// the worktree with HEAD runs a file's `clean` or `process` filter, chosen by `.gitattributes`
/// and the config, both of which an agent can write; an empty command runs nothing. They go in
/// as `GIT_CONFIG_KEY_n`/`GIT_CONFIG_VALUE_n`, which keep key and value apart whatever the
/// driver's name holds.
pub(crate) fn no_filters(dir: &Path) -> Result<Vec<(OsString, OsString)>> {
    let out = git(dir, &["config", "--null", "--name-only", "--list"])?;
    let drivers: BTreeSet<&[u8]> = out
        .split(|b| *b == 0)
        .filter_map(|key| {
            let rest = key.strip_prefix(b"filter.")?;
            let dot = rest.iter().rposition(|b| *b == b'.')?;
            rest.get(..dot)
        })
        .collect();
    let mut entries = Vec::new();
    for d in drivers {
        for (key, value) in [
            ("clean", ""),
            ("smudge", ""),
            ("process", ""),
            ("required", "false"),
        ] {
            // Bytes end to end: a name that is not UTF-8 must still name the same driver.
            let mut k = b"filter.".to_vec();
            k.extend_from_slice(d);
            k.push(b'.');
            k.extend_from_slice(key.as_bytes());
            entries.push((OsString::from_vec(k), OsString::from(value)));
        }
    }
    Ok(entries)
}

/// [`git`] with extra config entries, appended after any the environment already passes.
pub(crate) fn git_with(
    dir: &Path,
    config: &[(OsString, OsString)],
    args: &[&str],
) -> Result<Vec<u8>> {
    let mut cmd = Command::new("git");
    if !config.is_empty() {
        let first: usize = match std::env::var("GIT_CONFIG_COUNT") {
            Ok(n) => n
                .parse()
                .with_context(|| format!("GIT_CONFIG_COUNT {n:?} is not a number"))?,
            Err(_) => 0,
        };
        for (i, (k, v)) in config.iter().enumerate() {
            cmd.env(format!("GIT_CONFIG_KEY_{}", first + i), k)
                .env(format!("GIT_CONFIG_VALUE_{}", first + i), v);
        }
        cmd.env("GIT_CONFIG_COUNT", (first + config.len()).to_string());
    }
    let mut child = cmd
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.quotePath=false",
            "--no-pager",
        ])
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("running git: is it installed?")?;
    let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
        bail!("git started without its output pipes");
    };
    let (out, err) = std::thread::scope(|s| {
        let err = s.spawn(|| drain_capped(stderr, MAX_STDERR_BYTES));
        let out = read_capped(stdout, MAX_OUTPUT_BYTES);
        // Past the cap git is still writing: stop it so the stderr reader sees the end.
        if matches!(out, Ok((_, true))) {
            child.kill().context("stopping git after too much output")?;
        }
        let err = err.join().unwrap_or_else(|p| std::panic::resume_unwind(p));
        anyhow::Ok((out, err))
    })?;
    let status = child.wait().context("waiting for git")?;
    let (out, over) = out.context("reading git's output")?;
    if over {
        bail!(
            "git's output is over {} MiB: run it directly",
            MAX_OUTPUT_BYTES >> 20
        );
    }
    if !status.success() {
        let err = err.context("reading git's errors")?;
        let words: Vec<&str> = args.iter().take(1).copied().collect();
        return Err(GitFailed(format!(
            "git {} in {} failed: {}",
            words.join(" "),
            printable(&dir.display().to_string()),
            printable(String::from_utf8_lossy(&err).trim())
        ))
        .into());
    }
    Ok(out)
}

/// Up to `cap` bytes, and whether there were more.
fn read_capped(r: impl Read, cap: usize) -> io::Result<(Vec<u8>, bool)> {
    let mut buf = Vec::new();
    r.take(cap as u64 + 1).read_to_end(&mut buf)?;
    let over = buf.len() > cap;
    buf.truncate(cap);
    Ok((buf, over))
}

/// Up to `cap` bytes, reading the rest to the end so the writer never blocks on a full pipe.
fn drain_capped(mut r: impl Read, cap: usize) -> io::Result<Vec<u8>> {
    let (buf, _) = read_capped(&mut r, cap)?;
    io::copy(&mut r, &mut io::sink())?;
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_past_the_cap_is_refused_and_stderr_is_drained() {
        let (buf, over) = read_capped(&b"abcdef"[..], 4).unwrap();
        assert_eq!((buf.as_slice(), over), (&b"abcd"[..], true));
        let (buf, over) = read_capped(&b"abcd"[..], 4).unwrap();
        assert_eq!((buf.as_slice(), over), (&b"abcd"[..], false));
        let mut r = &b"0123456789"[..];
        assert_eq!(drain_capped(&mut r, 3).unwrap(), b"012");
        assert!(r.is_empty());
    }

    #[test]
    fn a_git_failure_names_the_command_and_keeps_git_message() {
        let dir = tempfile::tempdir().unwrap();
        let e = git(dir.path(), &["rev-parse", "HEAD"]).unwrap_err();
        assert!(e.downcast_ref::<GitFailed>().is_some());
        let e = e.to_string();
        assert!(e.starts_with("git rev-parse in "), "{e}");
        assert!(e.contains("not a git repository"), "{e}");
    }
}
