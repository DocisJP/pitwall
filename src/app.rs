//! The tool's name, in one place. Every name it leaves outside the process derives from it: the
//! config and state folders, the environment variables, the tmux options, sessions and buffers.

/// Expands to the tool's name as a literal, so `concat!` can build `&'static str` names from it.
macro_rules! name {
    () => {
        "pitwall"
    };
}
pub(crate) use name;

/// A tmux user option of ours, `@pitwall_<key>`, as a `&'static str`.
macro_rules! option {
    ($key:literal) => {
        concat!("@", $crate::app::name!(), "_", $key)
    };
}
pub(crate) use option;

/// A tmux name of ours (session, key table, buffer prefix), `pitwall-<key>`, as a `&'static str`.
macro_rules! tmux_name {
    ($key:literal) => {
        concat!($crate::app::name!(), "-", $key)
    };
}
pub(crate) use tmux_name;

pub const APP: &str = name!();

/// The environment variable `PITWALL_<key>`.
pub fn env(key: &str) -> String {
    format!("{}_{key}", APP.to_uppercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_derive_from_app() {
        assert_eq!(env("CONFIG"), "PITWALL_CONFIG");
        assert_eq!(option!("dir"), "@pitwall_dir");
        assert_eq!(tmux_name!("view"), "pitwall-view");
    }
}
