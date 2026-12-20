//! GitHub through the user's `gh` CLI (`docs/design/github.md`). pitwall reads freely, writes only
//! behind a person's confirmation, and never merges.

pub mod brief;
pub mod confirm;
pub mod diff;
pub mod gh;
pub mod git;
pub mod issue;
pub mod repo;

use anyhow::{Result, bail};

use crate::config::{Config, GithubConfig};

/// The `[github]` section, or an error that gives the lines to add.
pub fn require(config: &Config) -> Result<&GithubConfig> {
    match &config.github {
        Some(g) => Ok(g),
        None => bail!(
            "this workspace has no GitHub features: add to its config\n\n\
             [github]\n\
             clone = \"~/path/to/the/main/checkout\"\n"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn require_names_the_section_to_add() {
        let mut c = Config::builtin(Path::new("/home/x"), None);
        let e = require(&c).unwrap_err().to_string();
        assert!(e.contains("[github]\nclone = "), "{e}");
        c.github = Some(GithubConfig::new("/home/x/acme".into()));
        assert_eq!(require(&c).unwrap().remote, "origin");
    }
}
