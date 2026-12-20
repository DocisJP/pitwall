//! `pitwall diff` through the real binary (`docs/design/github.md` 4.1): an agent's branch from
//! its assignment record, and a PR fetched from a bare remote with the fake gh answering.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use common::Home;
use pitwall::assignments::{Assignment, Assignments};
use pitwall::config::Config;
use pitwall::github::repo::Repo;

fn git(dir: &Path, args: &[&str]) -> String {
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

/// A bare `origin`, a clone of it, and a commit `feat` on top of `main` that changes one owned
/// and one unowned file. Returns the clone, the base and the feat commit.
fn setup(home: &Home) -> (PathBuf, PathBuf, String, String) {
    let root = home.path();
    let bare = root.join("origin.git");
    git(
        root,
        &["init", "-q", "--bare", "-b", "main", bare.to_str().unwrap()],
    );
    let clone = root.join("work/acme");
    fs::create_dir_all(&clone).unwrap();
    git(&clone, &["init", "-q", "-b", "main"]);
    let url = format!("file://{}", bare.display());
    git(&clone, &["remote", "add", "origin", &url]);
    fs::create_dir(clone.join("src")).unwrap();
    fs::write(clone.join("src/poll.rs"), "fn poll() {}\n").unwrap();
    fs::write(clone.join("Cargo.toml"), "[package]\n").unwrap();
    git(&clone, &["add", "."]);
    git(&clone, &["commit", "-qm", "base"]);
    let base = git(&clone, &["rev-parse", "HEAD"]);
    git(&clone, &["push", "-q", "origin", "main"]);
    git(&clone, &["checkout", "-qb", "feat/42-retry"]);
    fs::write(clone.join("src/poll.rs"), "fn poll() { retry() }\n").unwrap();
    fs::write(clone.join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
    git(&clone, &["commit", "-qam", "retry"]);
    let head = git(&clone, &["rev-parse", "HEAD"]);
    (clone, bare, base, head)
}

fn config(home: &Home, clone: &Path, fake: &Path) {
    let mut text = Config::template(&home.path().join("home")).unwrap();
    text.push_str(&format!(
        "\n[github]\nclone = {:?}\nrepo = \"acme/widgets\"\ngh = {:?}\n",
        clone.display().to_string(),
        fake.display().to_string()
    ));
    home.write_config(&text);
}

fn run(home: &Home, args: &[&str], env: &[(&str, &Path)]) -> (bool, String, String) {
    let mut cmd = home.pitwall(args);
    for (k, v) in env {
        cmd.env(k, v);
    }
    let out = cmd.output().unwrap();
    (
        out.status.success(),
        String::from_utf8(out.stdout).unwrap(),
        String::from_utf8(out.stderr).unwrap(),
    )
}

#[test]
fn an_agents_branch_against_its_recorded_base() {
    let home = Home::new();
    let (clone, _, base, head) = setup(&home);
    let fake = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/bin/gh");
    config(&home, &clone, &fake);
    let record = Assignment {
        repo: Repo::parse("acme/widgets").unwrap(),
        issue: 42,
        title: "Retry".into(),
        branch: "feat/42-retry".into(),
        base_ref: "origin/main".into(),
        base_sha: base.clone(),
        worktree: clone.clone(),
        brief: home.path().join("brief.md"),
        owned: vec!["src/".into()],
        assigned_at: 1,
    };
    fs::create_dir_all(home.state_dir()).unwrap();
    Assignments::update(&Assignments::path(&home.state_dir()), |a| {
        a.add("E1", record)
    })
    .unwrap();

    let (ok, out, err) = run(&home, &["diff", "E1", "--owned"], &[]);
    assert!(ok, "{err}");
    let want_head = format!(
        "E1 · feat/42-retry vs origin/main@{} · 2 files +2 −1 · 1 outside owned\n\
         !M Cargo.toml  +1 −0\n M src/poll.rs  +1 −1\noutside owned: Cargo.toml\n",
        &base[..7]
    );
    assert!(out.starts_with(&want_head), "{out}");
    assert!(
        out.contains("\n── M src/poll.rs\n@@ -1 +1 @@\n-fn poll() {}\n+fn poll() { retry() }\n"),
        "{out}"
    );

    let (ok, out, err) = run(&home, &["diff", "E1", "--json"], &[]);
    assert!(ok, "{err}");
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["source"]["kind"], "agent");
    assert_eq!(v["source"]["head"], head.as_str());
    assert_eq!(v["files"][1]["path"], "src/poll.rs");
    assert_eq!(v["files"][1]["hunks"][0]["lines"][0]["kind"], "deleted");
    assert!(v.get("owned").is_none(), "{v}");

    let (ok, _, err) = run(&home, &["diff", "E9"], &[]);
    assert!(!ok);
    assert!(err.contains("E9 has no assignment"), "{err}");
}

#[test]
fn a_pr_is_fetched_into_a_private_ref_and_compared_with_its_base() {
    let home = Home::new();
    let (clone, bare, base, head) = setup(&home);
    // The PR head exists only on the remote, as GitHub keeps it.
    git(&clone, &["push", "-q", "origin", "HEAD:refs/pull/57/head"]);
    git(&clone, &["checkout", "-q", "main"]);
    git(&clone, &["branch", "-qD", "feat/42-retry"]);
    let fake_dir = tempfile::tempdir().unwrap();
    fs::write(
        fake_dir.path().join("pr_view.json"),
        format!(
            "{{\"baseRefOid\":\"{base}\",\"headRefOid\":\"{head}\",\"isCrossRepository\":true}}\n"
        ),
    )
    .unwrap();
    let log = fake_dir.path().join("log");
    let fake = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/bin/gh");
    config(&home, &clone, &fake);
    let env = [
        ("FAKE_GH_DIR", fake_dir.path()),
        ("FAKE_GH_LOG", log.as_path()),
    ];

    let (ok, out, err) = run(&home, &["diff", "--pr", "57", "--stat", "--owned"], &env);
    assert!(ok, "{err}");
    assert_eq!(
        out,
        format!(
            "PR #57 (fork) · {}...{} · 2 files +2 −1 · no owned files recorded\n \
             M Cargo.toml  +1 −0\n M src/poll.rs  +1 −1\n",
            &base[..7],
            &head[..7]
        )
    );
    assert_eq!(git(&clone, &["rev-parse", "refs/pitwall/pr/57"]), head);
    assert_eq!(
        git(&clone, &["branch", "--list"]),
        "* main",
        "no local branch"
    );
    let calls = fs::read_to_string(&log).unwrap();
    assert!(
        calls.contains(
            "[\"pr\",\"view\",\"57\",\"--repo\",\"github.com/acme/widgets\",\"--json\",\
             \"baseRefOid,headRefOid,isCrossRepository\"]"
        ),
        "{calls}"
    );
    assert!(!calls.contains("merge"), "{calls}");
    drop(bare);
}

#[test]
fn diff_needs_an_agent_or_a_pr_and_not_both() {
    let home = Home::new();
    for args in [&["diff"][..], &["diff", "E1", "--pr", "3"]] {
        let (ok, _, err) = run(&home, args, &[]);
        assert!(!ok, "{args:?}");
        assert!(err.contains("error:"), "{err}");
    }
}
