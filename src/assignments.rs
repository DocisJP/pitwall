//! Which issue each agent is on, and where: the record every later GitHub step reads
//! (`docs/design/github.md` 3.6). One file per workspace, in its state dir.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::github::repo::Repo;
use crate::store;

/// One agent's assignment. An unknown field is an error, so an older `pitwall` never drops what a
/// newer one wrote.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Assignment {
    pub repo: Repo,
    pub issue: u64,
    pub title: String,
    pub branch: String,
    pub base_ref: String,
    /// The commit the branch was made from, so a later diff compares against the same point even
    /// after `base_ref` moves.
    pub base_sha: String,
    pub worktree: PathBuf,
    /// The brief file the agent was handed.
    pub brief: PathBuf,
    /// The files the issue says this work owns. Empty when it says nothing.
    pub owned: Vec<String>,
    /// Unix seconds.
    pub assigned_at: u64,
}

/// Agent name to assignment: an agent holds one issue at a time.
#[derive(Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct Assignments(BTreeMap<String, Assignment>);

impl Assignments {
    pub fn path(state_dir: &Path) -> PathBuf {
        state_dir.join("assignments.json")
    }

    /// No file yet means no assignments; a file that does not parse is an error.
    pub fn load(path: &Path) -> Result<Self> {
        store::load(path)
    }

    /// Changes the file under its lock, and returns what `change` returns.
    pub fn update<R>(path: &Path, change: impl FnOnce(&mut Self) -> R) -> Result<R> {
        store::update(path, change)
    }

    pub fn get(&self, agent: &str) -> Option<&Assignment> {
        self.0.get(agent)
    }

    /// Every assignment, by agent name.
    pub fn list(&self) -> impl Iterator<Item = (&str, &Assignment)> {
        self.0.iter().map(|(agent, a)| (agent.as_str(), a))
    }

    /// Records the agent's assignment and returns the one it replaces.
    pub fn add(&mut self, agent: &str, assignment: Assignment) -> Option<Assignment> {
        self.0.insert(agent.into(), assignment)
    }

    pub fn remove(&mut self, agent: &str) -> Option<Assignment> {
        self.0.remove(agent)
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn assignment(issue: u64) -> Assignment {
        Assignment {
            repo: Repo::parse("acme/widgets").unwrap(),
            issue,
            title: "Retry the poll".into(),
            branch: format!("feat/{issue}-retry-the-poll"),
            base_ref: "origin/main".into(),
            base_sha: "3f2a1c9".into(),
            worktree: "/home/x/work/acme-wt/acme/E1".into(),
            brief: "/home/x/.local/state/pitwall/acme/briefs/E1.md".into(),
            owned: vec!["src/poll.rs".into()],
            assigned_at: 1_000,
        }
    }

    fn names(all: &Assignments) -> Vec<&str> {
        all.list().map(|(agent, _)| agent).collect()
    }

    #[test]
    fn missing_file_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        let all = Assignments::load(&Assignments::path(dir.path())).unwrap();
        assert_eq!(all, Assignments::default());
    }

    #[test]
    fn add_get_list_and_remove_round_trip_through_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = Assignments::path(&dir.path().join("acme"));
        for (agent, issue) in [("E2", 7), ("E1", 42)] {
            let replaced = Assignments::update(&path, |a| a.add(agent, assignment(issue))).unwrap();
            assert_eq!(replaced, None);
        }
        let all = Assignments::load(&path).unwrap();
        assert_eq!(names(&all), ["E1", "E2"]);
        assert_eq!(all.get("E1"), Some(&assignment(42)));

        let removed = Assignments::update(&path, |a| a.remove("E1")).unwrap();
        assert_eq!(removed, Some(assignment(42)));
        let all = Assignments::load(&path).unwrap();
        assert_eq!(names(&all), ["E2"]);
        assert_eq!(all.get("E1"), None);
    }

    #[test]
    fn a_second_assignment_replaces_the_first_and_hands_it_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = Assignments::path(dir.path());
        Assignments::update(&path, |a| a.add("E1", assignment(1))).unwrap();
        let replaced = Assignments::update(&path, |a| a.add("E1", assignment(2))).unwrap();
        assert_eq!(replaced, Some(assignment(1)));
        let all = Assignments::load(&path).unwrap();
        assert_eq!(all.get("E1"), Some(&assignment(2)));
    }

    #[test]
    fn writers_at_once_keep_every_change() {
        let dir = tempfile::tempdir().unwrap();
        let path = Assignments::path(dir.path());
        Assignments::update(&path, |a| {
            for i in 0..8 {
                a.add(&format!("old{i}"), assignment(i));
            }
        })
        .unwrap();
        std::thread::scope(|s| {
            for i in 0..8 {
                let path = &path;
                s.spawn(move || {
                    Assignments::update(path, |a| a.add(&format!("new{i}"), assignment(i))).unwrap()
                });
                s.spawn(move || {
                    Assignments::update(path, |a| a.remove(&format!("old{i}"))).unwrap()
                });
                // Readers take no lock: the rename alone must keep them off half a file.
                s.spawn(move || Assignments::load(path).unwrap());
            }
        });
        let all = Assignments::load(&path).unwrap();
        let want: Vec<String> = (0..8).map(|i| format!("new{i}")).collect();
        assert_eq!(names(&all), want);
    }

    #[test]
    fn a_broken_or_newer_file_is_an_error_and_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = Assignments::path(dir.path());
        Assignments::update(&path, |a| a.add("E1", assignment(1))).unwrap();
        let newer = fs::read_to_string(&path)
            .unwrap()
            .replace("\"issue\"", "\"added_later\": true, \"issue\"");
        for text in ["{not json", &newer] {
            fs::write(&path, text).unwrap();
            let err = Assignments::update(&path, |a| a.remove("E1")).unwrap_err();
            assert!(format!("{err:#}").contains("assignments.json"), "{err:#}");
            assert_eq!(fs::read_to_string(&path).unwrap(), text);
        }
    }
}
