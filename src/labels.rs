//! Labels say what an agent is on, set by hand with `pitwall label`. `pitwall` is the only writer
//! of this file, and every write goes through `update`, under a lock.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde::{Deserialize, Serialize};

#[derive(Debug, Default, Clone, PartialEq, Deserialize, Serialize)]
pub struct Labels(BTreeMap<String, String>);

impl Labels {
    pub fn path(state_dir: &Path) -> PathBuf {
        state_dir.join("labels.json")
    }

    /// No file yet means no labels; a file that does not parse is an error.
    pub fn load(path: &Path) -> Result<Self> {
        crate::store::load(path)
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        self.0.get(name).map(String::as_str)
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.0.keys().map(String::as_str)
    }

    /// An empty or blank text clears the label.
    pub fn set(&mut self, name: &str, text: &str) {
        let text = text.trim();
        if text.is_empty() {
            self.0.remove(name);
        } else {
            self.0.insert(name.into(), text.into());
        }
    }

    /// Changes the file under its lock.
    pub fn update(path: &Path, change: impl FnOnce(&mut Self)) -> Result<()> {
        crate::store::update(path, change)
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn missing_file_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            Labels::load(&Labels::path(dir.path())).unwrap(),
            Labels::default()
        );
    }

    #[test]
    fn round_trips_and_creates_the_folder() {
        let dir = tempfile::tempdir().unwrap();
        let path = Labels::path(&dir.path().join("pitwall"));
        Labels::update(&path, |l| {
            l.set("E1", "  API-12 plan  ");
            l.set("W2", "gate");
        })
        .unwrap();
        let back = Labels::load(&path).unwrap();
        assert_eq!(back.get("E1"), Some("API-12 plan"));
        assert_eq!(back.get("W2"), Some("gate"));
        let left: Vec<_> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| n.ends_with(".tmp"))
            .collect();
        assert!(left.is_empty(), "{left:?}");
    }

    #[test]
    fn writers_at_once_keep_every_change() {
        let dir = tempfile::tempdir().unwrap();
        let path = Labels::path(dir.path());
        let writers: Vec<_> = (1..=16)
            .map(|i| {
                let path = path.clone();
                std::thread::spawn(move || {
                    Labels::update(&path, |l| l.set(&format!("E{i}"), "on it")).unwrap()
                })
            })
            .collect();
        for w in writers {
            w.join().unwrap();
        }
        assert_eq!(Labels::load(&path).unwrap().names().count(), 16);
    }

    #[test]
    fn blank_clears() {
        let mut labels = Labels::default();
        labels.set("E1", "x");
        labels.set("E1", "   ");
        assert_eq!(labels.get("E1"), None);
    }

    #[test]
    fn a_broken_file_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = Labels::path(dir.path());
        fs::write(&path, "{not json").unwrap();
        let err = Labels::load(&path).unwrap_err();
        assert!(format!("{err:#}").contains("labels.json"), "{err:#}");
    }
}
