//! `pitwall workspace new|list|show|use|rm`, sections 3.1 and 3.3 of `docs/design/workspaces.md`.

use std::collections::BTreeSet;
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use clap::{Args, Subcommand};
use serde::Serialize;

use crate::app::APP;
use crate::config::{self, Config};
use crate::kinds::{self, KINDS};
use crate::labels::Labels;
use crate::tmux::Tmux;
use crate::workspace::{self, Dirs, Reason, Workspace};
use crate::{events, store, views};

#[derive(Debug, Subcommand)]
pub enum WorkspaceCommand {
    /// Create a workspace: its config and its state folder.
    New(NewArgs),
    /// Every workspace, its running agents, and which one this shell picks.
    List {
        /// Print JSON instead of a table.
        #[arg(long)]
        json: bool,
    },
    /// Print a workspace's config, its paths and why it was picked.
    Show { name: Option<String> },
    /// Write the marker that makes a folder, and those below it, pick a workspace.
    Use {
        name: String,
        /// Default: the current folder.
        dir: Option<PathBuf>,
    },
    /// Remove a workspace's config. Refuses while its tmux server has sessions.
    Rm {
        name: String,
        /// Also delete its labels and events.
        #[arg(long)]
        purge: bool,
    },
}

#[derive(Debug, Args)]
pub struct NewArgs {
    name: String,
    /// Copy this config instead of writing the built-in one.
    #[arg(long, value_name = "CONFIG.TOML")]
    from: Option<PathBuf>,
    /// Copy the labels and events in this folder. The originals stay.
    #[arg(long, value_name = "DIR")]
    state_from: Option<PathBuf>,
    /// Keep using this tmux socket, so agents already running on it stay reachable.
    #[arg(long, value_name = "LEGACY")]
    socket: Option<String>,
}

/// Every command but `show`, which needs the workspace the caller picks and ends in [`show`].
pub fn run(command: WorkspaceCommand, home: &Path, flag: Option<&str>) -> Result<()> {
    let dirs = Dirs::from_env(home);
    match command {
        WorkspaceCommand::New(args) => new(&dirs, home, &args),
        WorkspaceCommand::List { json } => list(&dirs, flag, json),
        WorkspaceCommand::Use { name, dir } => use_in(&dirs, &name, dir),
        WorkspaceCommand::Rm { name, purge } => remove(&dirs, &name, purge),
        WorkspaceCommand::Show { .. } => bail!("`workspace show` goes through `show`"),
    }
}

pub fn show(home: &Path, ws: &Workspace, reason: &Reason) -> Result<()> {
    let mut config = Config::load_from(&ws.config)?;
    mask_env(&mut config);
    let dirs = Dirs::from_env(home);
    for other in dirs.list()?.iter().filter(|o| o.name != ws.name) {
        check_sockets(ws, other)?;
    }
    println!("# workspace {} ({reason})", ws.name);
    println!("# from {}", ws.config.display());
    println!("# state in {}", ws.state_dir.display());
    println!("# tmux socket {}", ws.socket);
    print!("{}", toml::to_string_pretty(&config)?);
    Ok(())
}

/// `env` tables may hold secrets, a `secret_env` command may name where one is kept, and what
/// `show` prints ends up in terminals and bug reports.
fn mask_env(config: &mut Config) {
    for kind in KINDS {
        for value in (kind.envs)(config).into_iter().flat_map(|e| e.values_mut()) {
            "***".clone_into(value);
        }
        // The program stays: it says where the key comes from.
        let commands = (kind.secret_envs)(config)
            .into_iter()
            .flat_map(|s| s.values_mut());
        for arg in commands.flat_map(|c| c.iter_mut().skip(1)) {
            "***".clone_into(arg);
        }
    }
}

fn new(dirs: &Dirs, home: &Path, args: &NewArgs) -> Result<()> {
    let mut ws = dirs.workspace(&args.name)?;
    ensure!(
        !ws.config.try_exists()?,
        "workspace {} already exists ({}): pick another name, or remove it with `{APP} workspace rm {}`",
        ws.name,
        ws.config.display(),
        ws.name
    );
    let (text, notes) = new_config(home, &ws, args)?;
    let config = Config::from_toml(&text, home).with_context(|| match &args.from {
        Some(from) => format!("{} is not a config {APP} can use", from.display()),
        None => "the built-in config".to_owned(),
    })?;
    if let Some(socket) = config.tmux.socket_override() {
        ws.socket = socket.to_owned();
    }
    let others = dirs.list()?;
    for other in &others {
        check_sockets(&ws, other)?;
    }
    let copies = plan_state_copies(&ws, args.state_from.as_deref())?;

    ws.create_state_dir()?;
    for (from, to) in &copies {
        copy_private(from, to)
            .with_context(|| format!("copying {} to {}", from.display(), to.display()))?;
    }
    // Last, so a failure above leaves no half-made workspace.
    ws.create_config(&text)?;

    println!("created workspace {} ({})", ws.name, ws.config.display());
    println!("state in {}", ws.state_dir.display());
    for (from, _) in &copies {
        println!("copied {}", from.display());
    }
    println!("tmux socket {}", ws.socket);
    for note in notes {
        eprintln!("{APP}: {note}");
    }
    let mut all = others;
    all.push(ws);
    warn_shared_antigravity(&all);
    Ok(())
}

/// The text of the new config and what its author should know about it.
fn new_config(home: &Path, ws: &Workspace, args: &NewArgs) -> Result<(String, Vec<String>)> {
    ensure!(
        args.socket.as_deref() != Some(""),
        "--socket \"\" is the default tmux server, which no workspace may drive: leave --socket \
         out to use {}",
        ws.socket
    );
    let text = match &args.from {
        Some(from) => fs::read_to_string(from).with_context(|| {
            format!(
                "cannot read --from {} (leave --from out to start from the built-in setup)",
                from.display()
            )
        })?,
        None => Config::template(home)?,
    };
    let mut table: toml::Table = config::parse_toml(&text).with_context(|| match &args.from {
        Some(from) => format!("cannot parse {}", from.display()),
        None => "cannot parse the built-in config".to_owned(),
    })?;
    expand_folders(&mut table, home);

    let mut tmux = match table.remove("tmux") {
        Some(toml::Value::Table(t)) => t,
        Some(other) => bail!("[tmux] must be a table, got {other}"),
        None => toml::Table::new(),
    };
    // Before workspaces `""` was the default server; here it only means "no override".
    if tmux.get("socket").and_then(|s| s.as_str()) == Some("") {
        tmux.remove("socket");
    }
    if let Some(socket) = &args.socket {
        tmux.insert("socket".into(), stable_socket(socket)?.into());
    }
    let mut notes = Vec::new();
    match (&args.from, tmux.get("socket").and_then(|s| s.as_str())) {
        (Some(from), None) => notes.push(format!(
            "{} sets no tmux socket, which used to mean your default tmux server. This workspace \
             uses its own, {}: agents already running on the default server are not listed here \
             (reach them with `tmux attach -t <name>`, then start them again with `{APP} -w {} \
             start <name>`)",
            from.display(),
            ws.socket,
            ws.name
        )),
        (Some(_), Some(socket)) if args.socket.is_none() => notes.push(format!(
            "kept the legacy tmux socket {socket}, so running agents stay reachable: once they \
             are restarted, delete the `socket` line to move to {}",
            ws.socket
        )),
        _ => {}
    }
    if let Some(from) = &args.from {
        notes.extend(repo_settings_note(&table, from));
    }
    if !tmux.is_empty() {
        table.insert("tmux".into(), tmux.into());
    }
    Ok((toml::to_string_pretty(&table)?, notes))
}

/// Older versions always passed `<dir>/.agents/settings.json` to `agy`; now `repo_settings` asks
/// for it, so a config from then starts agents without the allow and deny lists they had. The
/// copy is left as it is: the repository's file may be one the user does not trust.
fn repo_settings_note(table: &toml::Table, from: &Path) -> Option<String> {
    let agy = table.get("kind")?.get("antigravity")?.as_table()?;
    if agy.contains_key("repo_settings") {
        return None;
    }
    let dir = Path::new(agy.get("dir")?.as_str()?);
    let file = dir.join(".agents/settings.json");
    file.is_file().then(|| {
        format!(
            "{} sets no `repo_settings` for antigravity, and {} exists. Older versions always \
             passed it to agy; now it is opt-in, so agents here start without its allow and deny \
             lists. Add `repo_settings = true` under [kind.antigravity] to pass it (only for \
             repositories you trust)",
            from.display(),
            file.display()
        )
    })
}

/// `~` written out in every folder key, so the file reads the same whoever's `$HOME` loads it.
fn expand_folders(table: &mut toml::Table, home: &Path) {
    if let Some(agents) = table.get_mut("agent").and_then(|a| a.as_table_mut()) {
        for agent in agents.iter_mut().filter_map(|(_, t)| t.as_table_mut()) {
            expand_folder(agent, "dir", home);
        }
    }
    let Some(kinds) = table.get_mut("kind").and_then(|k| k.as_table_mut()) else {
        return;
    };
    for kind in KINDS {
        let Some(table) = kinds.get_mut(kind.name).and_then(|k| k.as_table_mut()) else {
            continue;
        };
        for key in kind.folder_keys {
            match key.strip_prefix("*.") {
                Some(key) => {
                    for named in table.iter_mut().filter_map(|(_, t)| t.as_table_mut()) {
                        expand_folder(named, key, home);
                    }
                }
                None => expand_folder(table, key, home),
            }
        }
    }
}

fn expand_folder(table: &mut toml::Table, key: &str, home: &Path) {
    if let Some(toml::Value::String(path)) = table.get_mut(key)
        && let Ok(rest) = Path::new(path.as_str()).strip_prefix("~")
    {
        *path = home.join(rest).to_string_lossy().into_owned();
    }
}

/// A socket path made absolute, so it does not depend on the folder a command runs in.
fn stable_socket(socket: &str) -> Result<String> {
    if !socket.contains('/') {
        return Ok(socket.to_owned());
    }
    let path = std::path::absolute(socket).with_context(|| format!("--socket {socket}"))?;
    Ok(path.to_string_lossy().into_owned())
}

/// The files `--state-from` brings over. Never over a file the workspace already has.
fn plan_state_copies(ws: &Workspace, from: Option<&Path>) -> Result<Vec<(PathBuf, PathBuf)>> {
    let Some(from) = from else {
        return Ok(Vec::new());
    };
    if !from.try_exists()? {
        eprintln!(
            "{APP}: --state-from {} does not exist, so there are no labels or events to copy",
            from.display()
        );
        return Ok(Vec::new());
    }
    ensure!(
        from.is_dir(),
        "--state-from {} is not a folder",
        from.display()
    );
    let mut copies = Vec::new();
    for path in [Labels::path, events::path] {
        let (source, target) = (path(from), path(&ws.state_dir));
        if !source.try_exists()? {
            continue;
        }
        ensure!(
            !target.try_exists()?,
            "{} already exists, left by an earlier workspace {}: move it away, or leave out \
             --state-from to keep using it",
            target.display(),
            ws.name
        );
        copies.push((source, target));
    }
    Ok(copies)
}

/// Not `fs::copy`, which gives the copy the source's mode.
fn copy_private(from: &Path, to: &Path) -> io::Result<()> {
    let mut source = File::open(from)?;
    let mut target = store::private_file(OpenOptions::new().write(true).create_new(true), to)?;
    io::copy(&mut source, &mut target)?;
    target.sync_all()
}

/// The tmux server a socket setting reaches: `-L name` and the path tmux puts it at are one.
#[derive(Debug, PartialEq)]
enum Server {
    Name(String),
    Path(PathBuf),
}

fn server(socket: &str) -> Server {
    if !socket.contains('/') {
        return Server::Name(socket.to_owned());
    }
    let path = std::path::absolute(socket).unwrap_or_else(|_| socket.into());
    let real = |p: &Path| fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let tmpdir = env::var_os("TMUX_TMPDIR")
        .filter(|v| !v.is_empty())
        .map_or_else(|| PathBuf::from("/tmp"), PathBuf::from);
    if let (Some(name), Some(dir)) = (path.file_name(), path.parent())
        && dir
            .file_name()
            .is_some_and(|d| d.to_string_lossy().starts_with("tmux-"))
        && dir.parent().is_some_and(|p| real(p) == real(&tmpdir))
    {
        return Server::Name(name.to_string_lossy().into_owned());
    }
    Server::Path(real(&path))
}

/// Two workspaces on one server would drive each other's agents, since both may name one `E1`.
fn check_sockets(a: &Workspace, b: &Workspace) -> Result<()> {
    ensure!(
        server(&a.socket) != server(&b.socket),
        "{} and {} share the tmux socket {}, so their agents and prefixes would clash: change or \
         delete the `socket` line in one of them",
        a.config.display(),
        b.config.display(),
        a.socket
    );
    Ok(())
}

/// Antigravity finds a conversation by folder, so two workspaces on one `data_dir` and `dir` can
/// read each other's last message. Worth a warning, not a refusal.
fn warn_shared_antigravity(list: &[Workspace]) {
    let mut seen: Vec<(&str, PathBuf, PathBuf)> = Vec::new();
    for ws in list {
        let config = match Config::load_from(&ws.config) {
            Ok(config) => config,
            Err(e) => {
                eprintln!("{APP}: cannot check workspace {}: {e:#}", ws.name);
                continue;
            }
        };
        let Some(g) = config.kind.antigravity else {
            continue;
        };
        for (other, data_dir, dir) in &seen {
            if *data_dir == g.data_dir && *dir == g.dir {
                eprintln!(
                    "{APP}: warning: workspaces {other} and {} share the antigravity data_dir {} \
                     and dir {}, so each can show the other's last message",
                    ws.name,
                    data_dir.display(),
                    dir.display()
                );
            }
        }
        seen.push((&ws.name, g.data_dir, g.dir));
    }
}

#[derive(Serialize)]
struct Listing {
    workspaces: Vec<Row>,
}

#[derive(Serialize)]
struct Row {
    name: String,
    socket: String,
    /// The config still sets a legacy `[tmux] socket`.
    socket_override: bool,
    config: PathBuf,
    state_dir: PathBuf,
    agents: Vec<String>,
    /// Why this shell picks this workspace: `flag`, `tmux`, `marker` or `only`; else null.
    picked: Option<&'static str>,
    #[serde(skip)]
    source: Option<String>,
}

fn list(dirs: &Dirs, flag: Option<&str>, json: bool) -> Result<()> {
    let list = dirs.list()?;
    for (i, a) in list.iter().enumerate() {
        for b in &list[i + 1..] {
            check_sockets(a, b)?;
        }
    }
    let picked = if list.is_empty() && flag.is_none() {
        None
    } else {
        let tmux = env::var("TMUX").ok();
        let cwd = env::current_dir().context("reading the current folder")?;
        // Listing is how you find out why nothing is picked, so that is not fatal here.
        workspace::resolve(flag, tmux.as_deref(), &cwd, &list)
            .inspect_err(|e| eprintln!("{APP}: no workspace picked: {e:#}"))
            .ok()
    };
    let mut rows = Vec::new();
    for ws in &list {
        let reason = picked
            .as_ref()
            .filter(|(p, _)| p.name == ws.name)
            .map(|(_, r)| r);
        rows.push(Row {
            name: ws.name.clone(),
            socket_override: ws.socket != dirs.workspace(&ws.name)?.socket,
            socket: ws.socket.clone(),
            config: ws.config.clone(),
            state_dir: ws.state_dir.clone(),
            agents: running(ws)?,
            picked: reason.map(|r| match r {
                Reason::Flag => "flag",
                Reason::Tmux { .. } => "tmux",
                Reason::Marker { .. } => "marker",
                Reason::Only => "only",
            }),
            source: reason.map(Reason::to_string),
        });
    }
    warn_shared_antigravity(&list);
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&Listing { workspaces: rows })?
        );
    } else if rows.is_empty() {
        println!("no workspace yet: create one with `{APP} workspace new <name>`");
    } else {
        print_table(&rows);
    }
    Ok(())
}

fn print_table(rows: &[Row]) {
    let socket = |r: &Row| {
        let mark = if r.socket_override { " (override)" } else { "" };
        format!("{}{mark}", r.socket)
    };
    let width = |head: &str, cell: &dyn Fn(&Row) -> String| {
        rows.iter()
            .map(|r| cell(r).chars().count())
            .chain([head.len()])
            .max()
            .unwrap_or(0)
    };
    let name = width("NAME", &|r| r.name.clone());
    let sock = width("SOCKET", &socket);
    let state = width("STATE", &|r| r.state_dir.display().to_string());
    println!(
        "  {:name$}  {:sock$}  {:state$}  RUNNING",
        "NAME", "SOCKET", "STATE"
    );
    for r in rows {
        let agents = if r.agents.is_empty() {
            "-".to_owned()
        } else {
            r.agents.join(" ")
        };
        let why = r
            .source
            .as_ref()
            .map(|s| format!("  <- {s}"))
            .unwrap_or_default();
        println!(
            "{} {:name$}  {:sock$}  {:state$}  {agents}{why}",
            if r.picked.is_some() { '*' } else { ' ' },
            r.name,
            socket(r),
            r.state_dir.display().to_string(),
        );
    }
}

/// The agents with a live pane on the workspace's server.
fn running(ws: &Workspace) -> Result<Vec<String>> {
    let config = Config::load_from(&ws.config)?;
    let names: BTreeSet<String> = Tmux::new(&ws.socket)?
        .list_panes()?
        .into_iter()
        .filter(|p| !p.dead && kinds::require_kind(&config, &p.session).is_ok())
        .map(|p| p.session)
        .collect();
    Ok(names.into_iter().collect())
}

fn existing(dirs: &Dirs, name: &str) -> Result<Workspace> {
    workspace::validate_name(name)?;
    let list = dirs.list()?;
    let known: Vec<&str> = list.iter().map(|w| w.name.as_str()).collect();
    list.iter()
        .find(|w| w.name == name)
        .cloned()
        .with_context(|| {
            format!(
                "workspace {name} does not exist (known: {})",
                if known.is_empty() {
                    "none".to_owned()
                } else {
                    known.join(", ")
                }
            )
        })
}

fn use_in(dirs: &Dirs, name: &str, dir: Option<PathBuf>) -> Result<()> {
    existing(dirs, name)?;
    let dir = match dir {
        Some(dir) => dir,
        None => env::current_dir().context("reading the current folder")?,
    };
    ensure!(dir.is_dir(), "{} is not a folder", dir.display());
    let marker = workspace::write_marker(&dir, name)?;
    println!("wrote {}: workspace {name}", marker.display());
    Ok(())
}

fn remove(dirs: &Dirs, name: &str, purge: bool) -> Result<()> {
    let ws = existing(dirs, name)?;
    let tmux = Tmux::new(&ws.socket)?;
    let sessions: BTreeSet<String> = tmux.list_panes()?.into_iter().map(|p| p.session).collect();
    if !sessions.is_empty() {
        let prefix: Vec<String> = tmux
            .prefix()
            .iter()
            .map(|w| views::shell_quote(w))
            .collect();
        bail!(
            "workspace {name} still has tmux sessions on {} ({}): stop them first with `{APP} -w \
             {name} stop <name>`, or all at once with `{} kill-server`",
            ws.socket,
            sessions.into_iter().collect::<Vec<_>>().join(", "),
            prefix.join(" ")
        );
    }
    // State first: if it fails the workspace still exists and the command can run again.
    if purge && ws.state_dir.try_exists()? {
        fs::remove_dir_all(&ws.state_dir)
            .with_context(|| format!("removing {}", ws.state_dir.display()))?;
    }
    fs::remove_file(&ws.config).with_context(|| format!("removing {}", ws.config.display()))?;
    println!("removed workspace {name} ({})", ws.config.display());
    if purge {
        println!("removed its state in {}", ws.state_dir.display());
    } else {
        println!("labels and events stay in {}", ws.state_dir.display());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_socket_name_and_its_path_are_one_server() {
        let tmpdir = env::var("TMUX_TMPDIR")
            .ok()
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "/tmp".into());
        assert_eq!(server(&format!("{tmpdir}/tmux-501/acme")), server("acme"));
        assert_ne!(server("/home/x/socks/acme"), server("acme"));
        assert_ne!(server("acme"), server("acme-2"));
    }
}
