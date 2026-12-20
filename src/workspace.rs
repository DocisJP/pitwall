//! Workspaces: one name from which the config file, the state dir and the tmux socket all derive,
//! so they cannot drift apart. See `docs/design/workspaces.md`.
//!
//! A command learns its workspace from, in order: `--workspace`; the tmux server it runs inside
//! (`$TMUX`, matched against each workspace's effective socket, legacy override included) and a
//! `.pitwall` marker up from cwd, which must agree; the only workspace there is.
//! Every ambiguity is an error, never a silent pick.

use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;

use crate::app::{self, APP};
use crate::config;
use crate::display::display_safe;
use crate::store;
use crate::tmux::Tmux;

/// The file `pitwall workspace use` writes, found walking up from cwd like `.git`.
pub const MARKER: &str = concat!(".", app::name!());

/// Derived sockets are `pitwall-<name>`, used with `tmux -L`.
const SOCKET_PREFIX: &str = concat!(app::name!(), "-");

const MAX_NAME: usize = 32;

/// `[a-z0-9][a-z0-9-]{0,31}`: always safe in a socket name, a path and a tmux format.
pub fn validate_name(name: &str) -> Result<()> {
    let b = name.as_bytes();
    let ok = (1..=MAX_NAME).contains(&b.len())
        && matches!(b[0], b'a'..=b'z' | b'0'..=b'9')
        && b.iter()
            .all(|c| matches!(c, b'a'..=b'z' | b'0'..=b'9' | b'-'));
    ensure!(
        ok,
        "invalid workspace name {name:?}: use 1 to {MAX_NAME} of a-z, 0-9 and -, starting with a letter or digit"
    );
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Workspace {
    pub name: String,
    /// `<config home>/pitwall/workspaces/<name>.toml`.
    pub config: PathBuf,
    /// `<state home>/pitwall/<name>/`: `labels.json`, `events.jsonl` and their locks.
    pub state_dir: PathBuf,
    /// The socket as in the config: `pitwall-<name>` from [`Dirs::workspace`]; from
    /// [`Dirs::list`], the config file's legacy `[tmux] socket` instead when it sets one.
    pub socket: String,
}

impl Workspace {
    /// The state folder, for the user alone.
    pub fn create_state_dir(&self) -> Result<()> {
        store::private_dir(&self.state_dir)
            .with_context(|| format!("creating {}", self.state_dir.display()))
    }

    /// Writes a new config, in a folder of its own, both for the user alone. Refuses to replace one.
    pub fn create_config(&self, text: &str) -> Result<()> {
        if let Some(dir) = self.config.parent() {
            store::private_dir(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        store::private_file(
            OpenOptions::new().write(true).create_new(true),
            &self.config,
        )
        .and_then(|mut f| f.write_all(text.as_bytes()))
        .with_context(|| format!("writing {}", self.config.display()))
    }
}

/// The XDG config and state homes every workspace path derives from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dirs {
    config_home: PathBuf,
    state_home: PathBuf,
}

impl Dirs {
    pub fn new(config_home: impl Into<PathBuf>, state_home: impl Into<PathBuf>) -> Self {
        Self {
            config_home: config_home.into(),
            state_home: state_home.into(),
        }
    }

    /// `$XDG_CONFIG_HOME` else `~/.config`, `$XDG_STATE_HOME` else `~/.local/state`.
    pub fn from_env(home: &Path) -> Self {
        Self::new(
            config::xdg("XDG_CONFIG_HOME", home, ".config"),
            config::xdg("XDG_STATE_HOME", home, ".local/state"),
        )
    }

    pub fn workspaces_dir(&self) -> PathBuf {
        self.config_home.join(APP).join("workspaces")
    }

    /// The paths a workspace called `name` has, whether or not it exists.
    pub fn workspace(&self, name: &str) -> Result<Workspace> {
        validate_name(name)?;
        Ok(Workspace {
            name: name.to_owned(),
            config: self.workspaces_dir().join(format!("{name}.toml")),
            state_dir: self.state_home.join(APP).join(name),
            socket: format!("{SOCKET_PREFIX}{name}"),
        })
    }

    /// Every `<name>.toml` in the workspaces dir, sorted by name, each with its effective socket.
    /// A missing dir is no workspaces; other files are ignored, but a `.toml` whose name is not a
    /// valid workspace name, or that is not TOML, is an error: skipping it could let `$TMUX`
    /// resolve to another workspace.
    pub fn list(&self) -> Result<Vec<Workspace>> {
        let dir = self.workspaces_dir();
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e).with_context(|| format!("cannot read {}", dir.display())),
        };
        let mut out = Vec::new();
        for entry in entries {
            let path = entry
                .with_context(|| format!("cannot read {}", dir.display()))?
                .path();
            if path.extension().is_none_or(|e| e != "toml") || !path.is_file() {
                continue;
            }
            let stem = path.file_stem().unwrap_or_default().to_string_lossy();
            let mut ws = self
                .workspace(&stem)
                .with_context(|| format!("{} is not a workspace config", path.display()))?;
            if let Some(socket) = config::read_socket_override(&path)? {
                ws.socket = socket;
            }
            out.push(ws);
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }
}

/// The global user option that names the workspace a tmux server belongs to, set by the first
/// start on it.
pub const TAG: &str = app::option!("workspace");

/// The workspace's tmux server, checked to be its own before anything touches it.
pub fn connect(ws: &Workspace) -> Result<Tmux> {
    let tmux = Tmux::new(&ws.socket)?.owned_by(&ws.name);
    check_server(&tmux, ws)?;
    Ok(tmux)
}

/// Refuses a server tagged as another workspace's: two configs reach one server, which the static
/// checks of `workspace list` cannot see once a config is edited by hand. An untagged server
/// passes, whether new or started before tags; the next start tags it.
pub fn check_server(tmux: &Tmux, ws: &Workspace) -> Result<()> {
    match tmux.global_option(TAG)? {
        Some(tag) if tag != ws.name => bail!(
            "tmux socket {} belongs to workspace {tag}, not {}: two workspaces reach one server. \
             Check the `socket` line of each with `{APP} workspace list`",
            ws.socket,
            ws.name
        ),
        _ => Ok(()),
    }
}

/// Tags a running server as its handle's workspace's. A handle with no workspace tags nothing.
pub fn tag_server(tmux: &Tmux) -> Result<()> {
    match tmux.owner() {
        Some(name) => tmux.set_global_option(TAG, name),
        None => Ok(()),
    }
}

/// Why a workspace was picked. `Display` reads as the source: `marker /x/.pitwall`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reason {
    Flag,
    Tmux { socket: PathBuf },
    Marker { path: PathBuf },
    Only,
}

impl fmt::Display for Reason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Flag => f.write_str("--workspace"),
            Self::Tmux { socket } => write!(f, "tmux socket {}", socket.display()),
            Self::Marker { path } => write!(f, "marker {}", path.display()),
            Self::Only => f.write_str("the only workspace"),
        }
    }
}

/// A workspace name and where it came from, before checking that it exists.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Signal {
    name: String,
    reason: Reason,
}

/// `$TMUX` is `<socket path>,<pid>,<session>`. We run inside a workspace's server when that path
/// is a listed workspace's effective socket, or, failing that, is named `pitwall-<name>` (so an
/// unknown name is reported, not ignored). Any other socket, such as the user's own server, says
/// nothing.
fn tmux_signal(tmux_env: &str, list: &[Workspace]) -> Option<Signal> {
    let socket = Path::new(tmux_env.rsplitn(3, ',').last()?);
    let name = match list.iter().find(|w| reaches(&w.socket, socket)) {
        Some(w) => w.name.clone(),
        None => {
            let name = socket.file_name()?.to_str()?.strip_prefix(SOCKET_PREFIX)?;
            validate_name(name).ok()?;
            name.to_owned()
        }
    };
    Some(Signal {
        name,
        reason: Reason::Tmux {
            socket: socket.into(),
        },
    })
}

/// Whether a config `socket` reaches the server at `path`. A name is used with `tmux -L`, which
/// puts it in a directory `$TMUX` already spells out, so only the file name is compared.
fn reaches(socket: &str, path: &Path) -> bool {
    if socket.contains('/') {
        std::path::absolute(socket).is_ok_and(|s| s == path)
    } else {
        path.file_name().is_some_and(|f| f == socket)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MarkerFile {
    workspace: String,
}

/// A marker holds one short line; anything longer is not one.
const MARKER_MAX: u64 = 4096;

/// The nearest `.pitwall` in `cwd` or above it. A marker that cannot be read, is not a regular
/// file (a symlink, a folder, a fifo) or names an invalid workspace is an error, not skipped:
/// skipping would let an outer marker win silently, and a cloned repository can ship any of them.
fn find_marker(cwd: &Path) -> Result<Option<Signal>> {
    for dir in cwd.ancestors() {
        let path = dir.join(MARKER);
        let text = match read_marker(&path) {
            Ok(Some(text)) => text,
            Ok(None) => continue,
            Err(e) => return Err(e.context(format!("cannot read {}", path.display()))),
        };
        let marker: MarkerFile = toml::from_str(&text).with_context(|| {
            format!(
                "cannot parse {}: it must hold one line, workspace = \"<name>\"",
                path.display()
            )
        })?;
        validate_name(&marker.workspace).with_context(|| format!("in {}", path.display()))?;
        return Ok(Some(Signal {
            name: marker.workspace,
            reason: Reason::Marker { path },
        }));
    }
    Ok(None)
}

/// The marker's text, or `None` when there is none. The entry is checked without following a
/// link, then the opened file is checked to be that same entry, so a swap in between is caught.
fn read_marker(path: &Path) -> Result<Option<String>> {
    let entry = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    ensure!(
        entry.file_type().is_file(),
        "{} is not a regular file: a marker must be one, written by `{APP} workspace use`",
        path.display()
    );
    let file = File::open(path)?;
    let opened = file.metadata()?;
    ensure!(
        (opened.dev(), opened.ino()) == (entry.dev(), entry.ino()),
        "{} changed while it was read",
        path.display()
    );
    let mut text = String::new();
    file.take(MARKER_MAX + 1).read_to_string(&mut text)?;
    ensure!(
        text.len() as u64 <= MARKER_MAX,
        "{} is over {MARKER_MAX} bytes",
        path.display()
    );
    Ok(Some(text))
}

/// Writes the marker that makes `dir` pick workspace `name`. It goes to a new file beside the
/// marker, renamed over it, so a `.pitwall` symlink is replaced by a file, never written through.
/// An existing marker that is not a regular file is refused, as reading it would be.
pub fn write_marker(dir: &Path, name: &str) -> Result<PathBuf> {
    validate_name(name)?;
    let marker = dir.join(MARKER);
    match fs::symlink_metadata(&marker) {
        Ok(m) => ensure!(
            m.file_type().is_file(),
            "{} exists and is not a regular file: remove it first",
            marker.display()
        ),
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| format!("cannot read {}", marker.display())),
    }
    let tmp = dir.join(format!("{MARKER}.{}.tmp", std::process::id()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .with_context(|| format!("writing {}", tmp.display()))?;
    let written = file
        .write_all(format!("workspace = \"{name}\"\n").as_bytes())
        .and_then(|()| file.sync_all())
        .and_then(|()| fs::rename(&tmp, &marker));
    if let Err(e) = written {
        #[expect(
            clippy::let_underscore_must_use,
            reason = "best-effort cleanup of our own temp file; the write error is what matters"
        )]
        let _ = fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("writing {}", marker.display()));
    }
    Ok(marker)
}

/// What a command that changes something says first when a marker picked its workspace: the
/// marker may have come with a cloned repository, so the choice is never silent. The path is a
/// folder name anyone can pick, so it is made safe to print.
pub fn marker_notice(ws: &Workspace, reason: &Reason) -> Option<String> {
    matches!(reason, Reason::Marker { .. })
        .then(|| display_safe(&format!("workspace {}, picked by {reason}", ws.name), false))
}

/// Picks the workspace for one command. `flag` is `--workspace`, `tmux_env` is `$TMUX`, `list` is
/// [`Dirs::list`]. It reads no environment, only the marker files above `cwd`, and none of them
/// when `flag` is given.
pub fn resolve(
    flag: Option<&str>,
    tmux_env: Option<&str>,
    cwd: &Path,
    list: &[Workspace],
) -> Result<(Workspace, Reason)> {
    if let Some(name) = flag {
        return Ok((find(list, name, &Reason::Flag)?, Reason::Flag));
    }
    let tmux = tmux_env.and_then(|t| tmux_signal(t, list));
    let marker = find_marker(cwd)?;
    let signal = match (tmux, marker) {
        (Some(t), Some(m)) if t.name != m.name => bail!(
            "{} says workspace {}, but {} says {}: pass --workspace <name>, or fix the marker",
            t.reason,
            t.name,
            m.reason,
            m.name
        ),
        (Some(t), _) => t,
        (None, Some(m)) => m,
        (None, None) => {
            return match list {
                [only] => Ok((only.clone(), Reason::Only)),
                [] => bail!("no workspace exists: create one with `{APP} workspace new <name>`"),
                _ => bail!(
                    "{} workspaces exist ({}) and nothing picks one: pass --workspace <name>, \
                     or run `{APP} workspace use <name>` in this folder",
                    list.len(),
                    names(list)
                ),
            };
        }
    };
    Ok((find(list, &signal.name, &signal.reason)?, signal.reason))
}

fn find(list: &[Workspace], name: &str, source: &Reason) -> Result<Workspace> {
    validate_name(name).with_context(|| format!("from {source}"))?;
    match list.iter().find(|w| w.name == name) {
        Some(w) => Ok(w.clone()),
        None => bail!(
            "{source} names workspace {name}, which does not exist (known: {})",
            names(list)
        ),
    }
}

fn names(list: &[Workspace]) -> String {
    if list.is_empty() {
        return "none".to_owned();
    }
    list.iter()
        .map(|w| w.name.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn dirs() -> Dirs {
        Dirs::new("/home/x/.config", "/home/x/.local/state")
    }

    fn list(names: &[&str]) -> Vec<Workspace> {
        names.iter().map(|n| dirs().workspace(n).unwrap()).collect()
    }

    fn tmux(name: &str) -> String {
        format!("/tmp/tmux-501/pitwall-{name},123,0")
    }

    /// A temp tree with `a/.pitwall` (workspace a), `b/.pitwall` (b) and `none/` (no marker).
    fn tree() -> TempDir {
        let t = tempfile::tempdir().unwrap();
        for (dir, marker) in [("a", Some("a")), ("b", Some("b")), ("none", None)] {
            fs::create_dir(t.path().join(dir)).unwrap();
            if let Some(name) = marker {
                fs::write(
                    t.path().join(dir).join(MARKER),
                    format!("workspace = \"{name}\"\n"),
                )
                .unwrap();
            }
        }
        t
    }

    fn err(r: Result<(Workspace, Reason)>) -> String {
        format!("{:#}", r.unwrap_err())
    }

    #[test]
    fn names_follow_the_rule() {
        for ok in ["a", "0", "acme", "a-1", "x--y", "a-", &"a".repeat(32)] {
            assert!(validate_name(ok).is_ok(), "{ok:?} should be valid");
        }
        for bad in [
            "",
            "-a",
            "A",
            "a_b",
            "a.b",
            "a/b",
            "..",
            "a b",
            "é",
            &"a".repeat(33),
        ] {
            let e = validate_name(bad).unwrap_err().to_string();
            assert!(e.contains(&format!("{bad:?}")), "{e}");
        }
    }

    #[test]
    fn paths_derive_from_the_name() {
        let w = dirs().workspace("acme").unwrap();
        assert_eq!(
            w,
            Workspace {
                name: "acme".into(),
                config: "/home/x/.config/pitwall/workspaces/acme.toml".into(),
                state_dir: "/home/x/.local/state/pitwall/acme".into(),
                socket: "pitwall-acme".into(),
            }
        );
        assert!(dirs().workspace("Acme").is_err());
    }

    #[test]
    fn list_reads_the_workspaces_dir() {
        let t = tempfile::tempdir().unwrap();
        let d = Dirs::new(t.path().join("config"), t.path().join("state"));
        assert_eq!(d.list().unwrap(), vec![], "a missing dir is no workspaces");

        let ws = d.workspaces_dir();
        fs::create_dir_all(ws.join("dir.toml")).unwrap();
        for f in ["b.toml", "a.toml", "notes.txt", "a.toml~", ".DS_Store"] {
            fs::write(ws.join(f), "").unwrap();
        }
        let names: Vec<_> = d.list().unwrap().into_iter().map(|w| w.name).collect();
        assert_eq!(names, ["a", "b"]);

        fs::write(ws.join("Bad_Name.toml"), "").unwrap();
        let e = format!("{:#}", d.list().unwrap_err());
        assert!(
            e.contains("Bad_Name.toml") && e.contains("\"Bad_Name\""),
            "{e}"
        );
    }

    #[test]
    fn tmux_env_names_a_workspace_only_on_a_derived_socket() {
        let tmux_signal = |env: &str| tmux_signal(env, &[]);
        let s = tmux_signal(&tmux("a")).unwrap();
        assert_eq!(s.name, "a");
        assert_eq!(
            s.reason,
            Reason::Tmux {
                socket: "/tmp/tmux-501/pitwall-a".into()
            }
        );
        assert_eq!(
            tmux_signal("/tmp/a,b/pitwall-c,1,0").unwrap().name,
            "c",
            "a comma in the path"
        );
        for none in [
            "",
            "/tmp/tmux-501/default,1,0",
            "/tmp/tmux-501/legacy-acme,1,0",
            "/tmp/tmux-501/pitwall-,1,0",
            "/tmp/tmux-501/pitwall-Bad,1,0",
            "/tmp/tmux-501/xpitwall-a,1,0",
        ] {
            assert_eq!(tmux_signal(none), None, "{none:?}");
        }
    }

    #[test]
    fn list_gives_the_effective_socket() {
        let t = tempfile::tempdir().unwrap();
        let d = Dirs::new(t.path().join("config"), t.path().join("state"));
        let ws = d.workspaces_dir();
        fs::create_dir_all(&ws).unwrap();
        fs::write(ws.join("a.toml"), "[tmux]\nsocket = \"legacy-a\"\n").unwrap();
        fs::write(ws.join("b.toml"), "[kind.claude]\nprefix = \"E\"\n").unwrap();
        let sockets: Vec<_> = d.list().unwrap().into_iter().map(|w| w.socket).collect();
        assert_eq!(sockets, ["legacy-a", "pitwall-b"]);

        fs::write(ws.join("b.toml"), "[tmux]\nsocket = \"\"\n").unwrap();
        let e = format!("{:#}", d.list().unwrap_err());
        assert!(e.contains("b.toml") && e.contains("not allowed"), "{e}");
    }

    #[test]
    fn tmux_env_matches_a_legacy_override() {
        let mut ws = list(&["a", "b", "c"]);
        ws[0].socket = "legacy-a".into();
        ws[2].socket = "/home/x/socks/c".into();
        for (env, want) in [
            ("/tmp/tmux-501/legacy-a,1,0", Some("a")),
            ("/home/x/socks/c,1,0", Some("c")),
            ("/tmp/tmux-501/pitwall-b,1,0", Some("b")),
            ("/tmp/tmux-501/pitwall-a,1,0", Some("a")),
            ("/tmp/tmux-501/legacy-acme,1,0", None),
            ("/tmp/tmux-501/c,1,0", None),
            ("/elsewhere/socks/c,1,0", None),
        ] {
            assert_eq!(
                tmux_signal(env, &ws).map(|s| s.name).as_deref(),
                want,
                "{env}"
            );
        }

        let t = tree();
        let e = err(resolve(
            None,
            Some("/tmp/tmux-501/legacy-a,1,0"),
            &t.path().join("b"),
            &ws,
        ));
        assert!(e.contains("legacy-a") && e.contains("says b"), "{e}");
    }

    #[test]
    fn marker_is_the_nearest_one_up_from_cwd() {
        let t = tree();
        let deep = t.path().join("a/src/deep");
        fs::create_dir_all(&deep).unwrap();
        let s = find_marker(&deep).unwrap().unwrap();
        assert_eq!(s.name, "a");
        assert_eq!(
            s.reason,
            Reason::Marker {
                path: t.path().join("a").join(MARKER)
            }
        );

        fs::write(deep.join(MARKER), "workspace = \"b\"").unwrap();
        assert_eq!(find_marker(&deep).unwrap().unwrap().name, "b");

        assert_eq!(find_marker(&t.path().join("none")).unwrap(), None);
    }

    #[test]
    fn a_broken_marker_is_an_error_naming_it() {
        let t = tree();
        let path = t.path().join("a").join(MARKER);
        for (text, says) in [
            ("workspace = \"Bad\"", "\"Bad\""),
            ("workspace = 1", "workspace = \"<name>\""),
            ("name = \"a\"", "workspace = \"<name>\""),
            ("not toml", "workspace = \"<name>\""),
        ] {
            fs::write(&path, text).unwrap();
            let e = format!("{:#}", find_marker(&t.path().join("a")).unwrap_err());
            assert!(e.contains(&path.display().to_string()), "{text}: {e}");
            assert!(e.contains(says), "{text}: {e}");
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Kind {
        Flag,
        Tmux,
        Marker,
    }

    fn kind(r: &Reason) -> Kind {
        match r {
            Reason::Flag => Kind::Flag,
            Reason::Tmux { .. } => Kind::Tmux,
            Reason::Marker { .. } => Kind::Marker,
            Reason::Only => panic!("not expected with two workspaces"),
        }
    }

    /// Every combination of flag, `$TMUX` and marker over workspaces a and b.
    #[test]
    fn every_signal_combination() {
        use Kind::*;
        let t = tree();
        let ws = list(&["a", "b"]);
        // (flag, tmux, marker dir, Ok(name, reason) or Err(what the message names))
        type Want = std::result::Result<(&'static str, Kind), &'static [&'static str]>;
        let cases: &[(Option<&str>, Option<&str>, &str, Want)] = &[
            (
                None,
                None,
                "none",
                Err(&["2 workspaces", "a, b", "--workspace"]),
            ),
            (None, None, "a", Ok(("a", Marker))),
            (None, None, "b", Ok(("b", Marker))),
            (None, Some("a"), "none", Ok(("a", Tmux))),
            (None, Some("a"), "a", Ok(("a", Tmux))),
            (
                None,
                Some("a"),
                "b",
                Err(&["pitwall-a", "workspace a", "b/.pitwall", "says b"]),
            ),
            (None, Some("b"), "none", Ok(("b", Tmux))),
            (
                None,
                Some("b"),
                "a",
                Err(&["pitwall-b", "workspace b", "a/.pitwall", "says a"]),
            ),
            (None, Some("b"), "b", Ok(("b", Tmux))),
            (Some("a"), None, "none", Ok(("a", Flag))),
            (Some("a"), None, "a", Ok(("a", Flag))),
            (Some("a"), None, "b", Ok(("a", Flag))),
            (Some("a"), Some("a"), "none", Ok(("a", Flag))),
            (Some("a"), Some("a"), "b", Ok(("a", Flag))),
            (Some("a"), Some("b"), "a", Ok(("a", Flag))),
            (Some("a"), Some("b"), "b", Ok(("a", Flag))),
            (Some("b"), Some("a"), "a", Ok(("b", Flag))),
            (Some("b"), None, "none", Ok(("b", Flag))),
        ];
        for (flag, tm, dir, want) in cases {
            let env = tm.map(tmux);
            let got = resolve(*flag, env.as_deref(), &t.path().join(dir), &ws);
            let label = format!("flag {flag:?}, tmux {tm:?}, marker {dir}");
            match want {
                Ok((name, k)) => {
                    let (w, r) = got.unwrap_or_else(|e| panic!("{label}: {e:#}"));
                    assert_eq!((w.name.as_str(), kind(&r)), (*name, *k), "{label}");
                }
                Err(needles) => {
                    let e = err(got);
                    for n in *needles {
                        assert!(e.contains(n), "{label}: {e:?} lacks {n:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn no_signal_uses_the_only_workspace_or_says_how_to_make_one() {
        let t = tree();
        let cwd = t.path().join("none");
        let (w, r) = resolve(None, None, &cwd, &list(&["acme"])).unwrap();
        assert_eq!((w.name.as_str(), r), ("acme", Reason::Only));

        let e = err(resolve(None, None, &cwd, &[]));
        assert!(
            e.contains("no workspace exists") && e.contains("workspace new"),
            "{e}"
        );

        let e = err(resolve(None, Some(""), &cwd, &list(&["a", "b", "c"])));
        assert!(e.contains("3 workspaces") && e.contains("a, b, c"), "{e}");
    }

    #[test]
    fn a_foreign_tmux_server_is_no_signal() {
        let t = tree();
        let (w, r) = resolve(
            None,
            Some("/tmp/tmux-501/default,99,3"),
            &t.path().join("b"),
            &list(&["a", "b"]),
        )
        .unwrap();
        assert_eq!((w.name.as_str(), kind(&r)), ("b", Kind::Marker));
    }

    #[test]
    fn unknown_or_bad_names_are_errors_naming_their_source() {
        let t = tree();
        let none = t.path().join("none");
        let only_a = list(&["a"]);

        let e = err(resolve(Some("zz"), None, &none, &only_a));
        assert!(
            e.contains("--workspace names workspace zz") && e.contains("known: a"),
            "{e}"
        );

        let e = err(resolve(Some("Bad"), None, &none, &only_a));
        assert!(e.contains("--workspace") && e.contains("\"Bad\""), "{e}");

        let e = err(resolve(None, Some(&tmux("zz")), &none, &only_a));
        assert!(
            e.contains("tmux socket /tmp/tmux-501/pitwall-zz") && e.contains("zz"),
            "{e}"
        );

        let e = err(resolve(None, None, &t.path().join("b"), &only_a));
        let marker = t.path().join("b").join(MARKER);
        assert!(e.contains(&format!("marker {}", marker.display())), "{e}");
        assert!(
            e.contains("names workspace b") && e.contains("known: a"),
            "{e}"
        );

        let e = err(resolve(Some("a"), None, &none, &[]));
        assert!(e.contains("known: none"), "{e}");
    }

    #[test]
    fn the_flag_reads_no_marker() {
        let t = tree();
        fs::write(t.path().join("a").join(MARKER), "broken").unwrap();
        let cwd = t.path().join("a");
        let (w, _) = resolve(Some("b"), None, &cwd, &list(&["a", "b"])).unwrap();
        assert_eq!(w.name, "b");
        assert!(resolve(None, None, &cwd, &list(&["a", "b"])).is_err());
    }

    #[test]
    fn reasons_read_as_their_source() {
        assert_eq!(Reason::Flag.to_string(), "--workspace");
        assert_eq!(Reason::Only.to_string(), "the only workspace");
        let m = Reason::Marker {
            path: "/home/x/work/acme/.pitwall".into(),
        };
        assert_eq!(m.to_string(), "marker /home/x/work/acme/.pitwall");
    }

    #[test]
    fn a_marker_that_is_not_a_regular_file_is_refused() {
        let t = tree();
        let a = t.path().join("a");
        let elsewhere = t.path().join("elsewhere.toml");
        fs::write(&elsewhere, "workspace = \"b\"\n").unwrap();

        let inner = a.join("link");
        fs::create_dir(&inner).unwrap();
        std::os::unix::fs::symlink(&elsewhere, inner.join(MARKER)).unwrap();
        let e = format!("{:#}", find_marker(&inner).unwrap_err());
        assert!(
            e.contains("not a regular file") && e.contains("link/.pitwall"),
            "{e}"
        );

        // A folder named like a marker does not let the outer marker (a) win.
        let folder = a.join("folder");
        fs::create_dir_all(folder.join(MARKER)).unwrap();
        let e = format!("{:#}", find_marker(&folder).unwrap_err());
        assert!(e.contains("not a regular file"), "{e}");
    }

    #[test]
    fn a_marker_over_the_size_cap_is_refused() {
        let t = tree();
        let a = t.path().join("a");
        let text = format!("workspace = \"a\"\n#{}\n", "x".repeat(64 * 1024));
        fs::write(a.join(MARKER), text).unwrap();
        let e = format!("{:#}", find_marker(&a).unwrap_err());
        assert!(e.contains("over 4096 bytes"), "{e}");
    }

    #[test]
    fn writing_a_marker_never_follows_a_symlink() {
        let t = tree();
        let dir = t.path().join("none");
        let target = t.path().join("victim");
        fs::write(&target, "keep me").unwrap();
        std::os::unix::fs::symlink(&target, dir.join(MARKER)).unwrap();

        let e = format!("{:#}", write_marker(&dir, "a").unwrap_err());
        assert!(e.contains("not a regular file"), "{e}");
        assert_eq!(fs::read_to_string(&target).unwrap(), "keep me");

        // A dangling link, which a plain write would create its target through.
        fs::remove_file(dir.join(MARKER)).unwrap();
        std::os::unix::fs::symlink(t.path().join("made"), dir.join(MARKER)).unwrap();
        assert!(write_marker(&dir, "a").is_err());
        assert!(!t.path().join("made").exists());
    }

    #[test]
    fn writing_a_marker_replaces_a_regular_one_and_leaves_no_temp_file() {
        let t = tree();
        let dir = t.path().join("a");
        let path = write_marker(&dir, "b").unwrap();
        assert_eq!(path, dir.join(MARKER));
        assert_eq!(find_marker(&dir).unwrap().unwrap().name, "b");
        let left: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(left, [MARKER]);
        assert!(write_marker(&dir, "../x").is_err());
    }

    #[test]
    fn only_a_marker_pick_is_announced_and_its_path_is_safe_to_print() {
        let ws = dirs().workspace("acme").unwrap();
        for quiet in [
            Reason::Flag,
            Reason::Only,
            Reason::Tmux {
                socket: "/s".into(),
            },
        ] {
            assert_eq!(marker_notice(&ws, &quiet), None, "{quiet}");
        }
        let reason = Reason::Marker {
            path: "/home/x/clone\x1b]0;pwned\x07\n/.pitwall".into(),
        };
        let note = marker_notice(&ws, &reason).unwrap();
        assert!(
            note.starts_with("workspace acme, picked by marker /home/x/clone"),
            "{note}"
        );
        assert!(!note.contains(['\x1b', '\x07', '\n']), "{note:?}");
    }
}
