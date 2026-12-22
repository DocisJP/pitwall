use std::env;
use std::ffi::OsString;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};

use pitwall::app::APP;
use pitwall::config::{self, Config};
use pitwall::display::display_safe;
use pitwall::graph::{self, GraphCommand};
use pitwall::kinds::{self, Ctx, StartArgs};
use pitwall::labels::Labels;
use pitwall::service::{self, Verb};
use pitwall::workspace::{self, Dirs, Reason, Workspace};
use pitwall::workspace_cmd::{self, WorkspaceCommand};
use pitwall::{evals, events, github, guide, launch, report, views};

/// One terminal panel for every coding agent. With no command, the panel itself.
#[derive(Parser)]
#[command(name = APP, version)]
struct Cli {
    /// The workspace to act on. Default: the tmux server this runs in, else a `.pitwall` marker
    /// in this folder or above it, else the only workspace there is.
    #[arg(short = 'w', long, global = true, value_name = "NAME")]
    workspace: Option<String>,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// One line per agent: state, what it is on, its last message and cost.
    Status {
        /// Print JSON instead of a table.
        #[arg(long)]
        json: bool,
        /// Only these agents. Default: every running agent and every labelled one.
        names: Vec<String>,
    },
    /// Every agent at this moment, as one JSON document: name, kind, state, model, label, folder
    /// and the last line of its last message.
    Snapshot {
        /// The only format so far; required so a table can come later without changing it.
        #[arg(long, required = true)]
        json: bool,
    },
    /// Make sure the first COUNT agents of a kind run, starting only the missing ones.
    Up {
        #[arg(help = format!("The kind: {}", kinds::names_help()))]
        kind: String,
        count: u32,
        #[command(flatten)]
        start: StartFlags,
    },
    /// Start agents by name.
    Start {
        #[arg(required = true)]
        names: Vec<String>,
        #[command(flatten)]
        start: StartFlags,
    },
    /// Open an agent's terminal here.
    Attach { name: String },
    /// Open agents side by side in one tmux view, in terminal tabs, or here.
    Open {
        /// The agents. Default: every running one.
        #[arg(conflicts_with = "panels")]
        names: Vec<String>,
        /// Side by side in one view (the default for more than one).
        #[arg(long, group = "how")]
        split: bool,
        /// One terminal tab each: Windows Terminal on WSL, iTerm2 or Terminal.app on macOS.
        #[arg(long, group = "how")]
        tabs: bool,
        /// This terminal, one agent.
        #[arg(long, group = "how")]
        here: bool,
        /// The first N running agents.
        #[arg(long)]
        panels: Option<usize>,
    },
    /// The border line of a view pane, for tmux to call.
    #[command(hide = true)]
    Title { name: String },
    /// Wait until an agent finishes with a «terminado» line or stops on a question, print
    /// `<name>: <event> <text>` and exit. The event goes to the log `pitwall events` prints.
    Watch,
    /// The log of «terminado» and waiting events, oldest first.
    Events {
        /// Print JSON instead of lines.
        #[arg(long)]
        json: bool,
    },
    /// Attach to one agent inside a `pitwall-view` pane and reattach if it restarts. The view
    /// passes `--workspace`, since the pane cannot resolve it from its own environment.
    #[command(hide = true)]
    Follow { name: String },
    /// Run an agent's command with the keys its kind's `secret_env` names. tmux runs this in the
    /// agent's pane, in place of the command, and it becomes the command.
    #[command(hide = true)]
    Launch {
        name: String,
        /// The workspace's config file. The pane cannot find it by the workspace's name: the
        /// agent's own `env` may change where configs are looked for.
        #[arg(long)]
        config: PathBuf,
        /// The start it belongs to.
        #[arg(long)]
        mark: launch::Mark,
        #[arg(last = true, required = true)]
        command: String,
    },
    /// Give an idle agent an empty context. Refuses while it works.
    Clear { name: String },
    /// Hand an idle agent a brief file as its next turn, then label it. Refuses while the agent
    /// works, waits on a question or its pane is in copy mode. With --issue, the brief comes
    /// from a GitHub issue, in a worktree and branch of its own.
    Assign {
        name: String,
        /// The brief file. Leave it out with --issue.
        #[arg(required_unless_present = "issue", conflicts_with = "issue")]
        brief: Option<PathBuf>,
        /// The label to set. Default: the brief's first line.
        #[arg(long, conflicts_with = "issue")]
        label: Option<String>,
        #[command(flatten)]
        issue: IssueFlags,
    },
    /// End the agent's process and start a fresh one, same name, folder and model.
    Restart { name: String },
    /// End the agent's tmux session.
    Stop { name: String },
    /// Say what an agent is on, shown in place of its first prompt.
    Label {
        name: String,
        /// The label. Leave it out with --clear.
        #[arg(required_unless_present = "clear")]
        text: Option<String>,
        #[arg(long, conflicts_with = "text")]
        clear: bool,
    },
    /// An agent's branch against the base it was assigned from, or a pull request's diff.
    Diff {
        /// The agent. Leave it out with --pr.
        #[arg(required_unless_present = "pr", conflicts_with = "pr")]
        name: Option<String>,
        /// A pull request of the workspace's repository, fetched into refs/pitwall/pr/<N>.
        #[arg(long, value_name = "N")]
        pr: Option<u64>,
        /// Only the list of files, not the hunks.
        #[arg(long)]
        stat: bool,
        /// Mark changed files outside the assignment's owned files, and list owned ones untouched.
        #[arg(long)]
        owned: bool,
        /// Print JSON instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Who calls a symbol, what a change can affect and which tests reach a file, in the git
    /// worktree of the current folder. Needs codegraph, and no workspace.
    Graph {
        #[command(subcommand)]
        command: GraphCommand,
    },
    /// The same as `workspace show`.
    Config,
    /// Create, list, pick and remove workspaces.
    Workspace {
        #[command(subcommand)]
        command: WorkspaceCommand,
    },
    /// Eval suites: files that describe tasks for agents. They can be checked, not run yet.
    Eval {
        #[command(subcommand)]
        command: EvalCommand,
    },
}

#[derive(Subcommand)]
enum EvalCommand {
    /// Read suites and print each one's plan, or every problem with its file and key. Starts no
    /// program and needs no workspace.
    Check {
        /// Suite folders, each holding a suite.toml.
        #[arg(required = true)]
        suites: Vec<PathBuf>,
    },
}

/// `assign --issue` and what goes with it (`docs/design/github.md` 3).
#[derive(clap::Args)]
struct IssueFlags {
    /// An open issue of the workspace's repository. Its worktree is
    /// `<worktrees>/<workspace>/<agent>`, its branch `<type>/<N>-<slug>` from the base (no slug
    /// when the author has no write access), its brief made from the issue and the rules file.
    #[arg(long, value_name = "N")]
    issue: Option<u64>,
    /// The branch on the remote to start from. Default: `[github] base`, else the default branch.
    #[arg(long, requires = "issue", value_name = "BRANCH")]
    base: Option<String>,
    /// The branch type. Default: from the labels (bug → fix, documentation → docs, …), else feat.
    #[arg(long = "type", requires = "issue", value_name = "TYPE")]
    kind: Option<String>,
    /// The files the agent may change, comma separated, for `diff --owned`. Default: the issue's
    /// `Owned files:` line, taken only when its author has write access.
    #[arg(long, requires = "issue", value_name = "FILES")]
    owns: Option<String>,
    /// Do not clear the agent when it is idle in its worktree already.
    #[arg(long, requires = "issue")]
    keep_context: bool,
    /// Print the plan and the brief, and change nothing (the base is still fetched).
    #[arg(long, requires = "issue")]
    dry_run: bool,
    /// Go ahead without asking.
    #[arg(long, requires = "issue")]
    yes: bool,
    /// Assign an issue whose author has no write access, whose text is untrusted: give the
    /// version the plan prints, so an edit after you read it refuses instead.
    #[arg(long, requires = "issue", value_name = "VERSION")]
    untrusted: Option<String>,
}

#[derive(clap::Args)]
struct StartFlags {
    /// The folder the agent works in. Default: the config's.
    #[arg(long)]
    dir: Option<PathBuf>,
    #[arg(long, help = kinds::model_help())]
    model: Option<String>,
    #[arg(long, help = kinds::effort_help())]
    effort: Option<String>,
}

impl From<StartFlags> for StartArgs {
    fn from(f: StartFlags) -> Self {
        Self {
            dir: f.dir,
            model: f.model,
            effort: f.effort,
        }
    }
}

/// Prints the error chain as `main() -> Result` would, but safe for the terminal: it can carry
/// a tool's stderr or an agent's text.
fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("Error: {}", display_safe(&format!("{e:?}"), true));
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<()> {
    let mut cli = Cli::parse();
    // It reads a folder and no workspace, so neither HOME nor a legacy variable matters to it.
    if let Some(Command::Eval {
        command: EvalCommand::Check { suites },
    }) = &cli.command
    {
        return evals::run_check(suites);
    }
    let home = config::home_dir()?;
    // `workspace new` is what the refusal tells you to run, with those variables still set.
    if !matches!(
        cli.command,
        Some(Command::Workspace {
            command: WorkspaceCommand::New(_)
        })
    ) {
        refuse_legacy_env(&home)?;
    }
    match cli.command {
        Some(Command::Workspace {
            command: WorkspaceCommand::Show { name },
        }) => {
            if let Some(name) = name {
                if let Some(flag) = cli.workspace.as_ref().filter(|f| **f != name) {
                    bail!("--workspace {flag} and `show {name}` name two workspaces: pass one");
                }
                cli.workspace = Some(name);
            }
            cli.command = Some(Command::Config);
        }
        Some(Command::Workspace { command }) => {
            return workspace_cmd::run(command, &home, cli.workspace.as_deref());
        }
        Some(Command::Launch {
            name,
            config,
            mark,
            command,
        }) => return launch::run(&config, &name, &mark, &command),
        Some(Command::Graph { command }) => return print_all(&graph::run(&command)?),
        command => cli.command = command,
    }
    let picked = pick_workspace(&home, cli.workspace.as_deref());
    if let Some(Command::Follow { name }) = &cli.command {
        return views::follow(&workspace::connect(&picked?.ws)?, name);
    }
    let Some(command) = cli.command else {
        let ws = picked?.ws;
        let config = Config::load_from(&ws.config)?;
        return pitwall::tui::run(&ws, &config);
    };
    // tmux calls this every few seconds and shows whatever it prints, so it never fails.
    if let Command::Title { name } = &command {
        match picked.and_then(|p| p.context()) {
            Ok(ctx) => title(&ctx, name),
            Err(_) => print!(" {name} "),
        }
        return Ok(());
    }
    let picked = picked?;
    if matches!(
        command,
        Command::Up { .. }
            | Command::Start { .. }
            | Command::Clear { .. }
            | Command::Assign { .. }
            | Command::Restart { .. }
            | Command::Stop { .. }
            | Command::Label { .. }
    ) && let Some(note) = workspace::marker_notice(&picked.ws, &picked.reason)
    {
        eprintln!("{APP}: {note}");
    }
    match command {
        Command::Config => return workspace_cmd::show(&home, &picked.ws, &picked.reason),
        Command::Events { json } => return print_events(&picked.ws, json),
        Command::Diff {
            name,
            pr,
            stat,
            owned,
            json,
        } => return diff(&picked.ws, name.as_deref(), pr, stat, owned, json),
        _ => {}
    }
    let labels_path = Labels::path(&picked.ws.state_dir);
    let mut ctx = picked.context()?;
    match command {
        Command::Status { json, names } => status(&ctx, &picked, &names, json),
        Command::Watch => {
            let found = service::watch(
                &mut ctx,
                &labels_path,
                &events::path(&picked.ws.state_dir),
                WATCH_POLL,
            )?;
            for e in found {
                println!("{}", e.line());
            }
            Ok(())
        }
        Command::Snapshot { json: _ } => {
            let snapshot = service::snapshot(&ctx, &picked.ws.name)?;
            println!("{}", serde_json::to_string_pretty(&snapshot)?);
            Ok(())
        }
        Command::Up { kind, count, start } => {
            let names = kinds::numbered(&ctx.config, &kind, count)?;
            start_missing(&ctx, &names, &start.into())
        }
        Command::Start { names, start } => start_missing(&ctx, &names, &start.into()),
        Command::Attach { name } => {
            kinds::require_kind(&ctx.config, &name)?;
            guide::attach(&ctx.tmux, &name, views::theme(&ctx.config))
        }
        Command::Open {
            names,
            split,
            tabs,
            here,
            panels,
        } => open(&ctx, &picked.ws.name, names, panels, split, tabs, here),
        Command::Clear { name } => {
            service::act(&ctx, Verb::Clear, &name)?;
            println!("{name}: {}", service::done(&ctx, Verb::Clear, &name));
            Ok(())
        }
        Command::Assign {
            name,
            brief,
            label,
            issue,
        } => match (issue.issue, brief) {
            (Some(n), _) => assign_issue(&ctx, &picked.ws, &labels_path, &name, n, &issue),
            (None, Some(brief)) => {
                let paste = service::assign(&ctx, &labels_path, &name, &brief, label.as_deref())?;
                if let Some(note) = paste.note(&name) {
                    eprintln!("{APP}: {note}");
                }
                println!("{name} has the brief");
                Ok(())
            }
            (None, None) => bail!("give a brief file or --issue N"),
        },
        Command::Restart { name } => {
            service::act(&ctx, Verb::Restart, &name)?;
            if kinds::is_named(&ctx.config, &name) {
                println!("{name} restarted with its own command");
            } else {
                println!("{name} restarted with an empty context");
            }
            Ok(())
        }
        Command::Stop { name } => {
            service::act(&ctx, Verb::Stop, &name)?;
            println!("{name} stopped");
            Ok(())
        }
        Command::Label { name, text, clear } => {
            let text = if clear {
                ""
            } else {
                text.as_deref().unwrap_or("")
            };
            service::set_label(&ctx, &labels_path, &name, text)
        }
        Command::Config
        | Command::Workspace { .. }
        | Command::Follow { .. }
        | Command::Launch { .. }
        | Command::Events { .. }
        | Command::Diff { .. }
        | Command::Eval { .. }
        | Command::Graph { .. }
        | Command::Title { .. } => {
            unreachable!("handled above")
        }
    }
}

/// Prints `text`. A reader that stops early, such as `head`, has what it wanted.
fn print_all(text: &str) -> Result<()> {
    match io::stdout().write_all(text.as_bytes()) {
        Err(e) if e.kind() != io::ErrorKind::BrokenPipe => Err(e).context("writing the answer"),
        _ => Ok(()),
    }
}

/// The workspace one command runs in, picked once, and why.
struct Picked {
    ws: Workspace,
    reason: Reason,
}

impl Picked {
    /// The workspace's config, its tmux server and its labels.
    fn context(&self) -> Result<Ctx> {
        let config = Config::load_from(&self.ws.config)?;
        let tmux = workspace::connect(&self.ws)?;
        let labels = Labels::load(&Labels::path(&self.ws.state_dir))?;
        Ok(Ctx::new(config, tmux, labels).read_from(&self.ws.config))
    }
}

/// The workspace made when there is none, so the first command works with no setup at all.
const IMPLICIT: &str = "default";

/// Resolves the workspace from `--workspace`, `$TMUX`, the marker and the list. With no workspace
/// at all and no flag, the built-in template becomes workspace `default`, written to disk only
/// once it is the one picked: a second `workspace new` then makes the choice explicit instead of
/// silently orphaning its agents and labels.
fn pick_workspace(home: &Path, flag: Option<&str>) -> Result<Picked> {
    let dirs = Dirs::from_env(home);
    let list = dirs.list()?;
    let tmux = env::var("TMUX").ok();
    let cwd = env::current_dir().context("reading the current folder")?;
    if !list.is_empty() || flag.is_some() {
        let (ws, reason) = workspace::resolve(flag, tmux.as_deref(), &cwd, &list)?;
        return Ok(Picked { ws, reason });
    }
    let implicit = dirs.workspace(IMPLICIT)?;
    let (ws, reason) =
        workspace::resolve(None, tmux.as_deref(), &cwd, std::slice::from_ref(&implicit))?;
    create_implicit(home, &ws)?;
    Ok(Picked { ws, reason })
}

/// Writes the built-in template as `ws`'s config and makes its state dir. Refuses when a config
/// from before workspaces exists: starting fresh beside it would ignore it silently.
fn create_implicit(home: &Path, ws: &Workspace) -> Result<()> {
    let config_home = xdg_home("XDG_CONFIG_HOME", home, ".config");
    let state_home = xdg_home("XDG_STATE_HOME", home, ".local/state");
    for old in [APP, LEGACY_APP] {
        let from = config_home.join(old).join("config.toml");
        if from.try_exists().unwrap_or(true) {
            bail!(
                "{} is a config from before workspaces, which {APP} no longer reads. Make it a \
                 workspace once with:\n  {}",
                from.display(),
                new_command(&from, &state_home.join(old))
            );
        }
    }
    ws.create_state_dir()?;
    ws.create_config(&Config::template(home)?)?;
    eprintln!(
        "{APP}: no workspace yet, so created {} with the built-in setup ({})",
        ws.name,
        ws.config.display()
    );
    Ok(())
}

/// The tool's name before the rename, whose variables and files a migration still meets.
const LEGACY_APP: &str = "ag";

/// `<APP>_CONFIG`/`<APP>_STATE_DIR` (and the `AG_` ones from before the rename) chose the config
/// and state dir separately, so forgetting one mixed two managers. They are refused, not ignored,
/// with the one command that replaces them.
fn refuse_legacy_env(home: &Path) -> Result<()> {
    for app in [APP, LEGACY_APP] {
        let var = |key: &str| format!("{}_{key}", app.to_uppercase());
        let get = |key: &str| env::var_os(var(key)).filter(|v| !v.is_empty());
        let (config, state) = (get("CONFIG"), get("STATE_DIR"));
        if config.is_none() && state.is_none() {
            continue;
        }
        let set: Vec<String> = [("CONFIG", &config), ("STATE_DIR", &state)]
            .into_iter()
            .filter(|(_, v)| v.is_some())
            .map(|(k, _)| var(k))
            .collect();
        let or = |v: &Option<OsString>, default: PathBuf| v.clone().map_or(default, PathBuf::from);
        let from = or(
            &config,
            xdg_home("XDG_CONFIG_HOME", home, ".config")
                .join(app)
                .join("config.toml"),
        );
        let state_from = or(
            &state,
            xdg_home("XDG_STATE_HOME", home, ".local/state").join(app),
        );
        bail!(
            "{} is set, but {APP} no longer reads it: a config and a state dir are now one \
             workspace. Make it one once with:\n  {}\nthen unset {} and pass `-w <name>`.",
            set.join(" and "),
            new_command(&from, &state_from),
            set.join(" "),
        );
    }
    Ok(())
}

/// The `workspace new` line that turns an old config and state dir into a workspace.
fn new_command(from: &Path, state_from: &Path) -> String {
    format!(
        "{APP} workspace new <name> --from {} --state-from {}",
        views::shell_quote(&from.to_string_lossy()),
        views::shell_quote(&state_from.to_string_lossy())
    )
}

/// `$<var>` when set and not empty, else `home/<fallback>`.
fn xdg_home(var: &str, home: &Path, fallback: &str) -> PathBuf {
    env::var_os(var)
        .filter(|v| !v.is_empty())
        .map_or_else(|| home.join(fallback), PathBuf::from)
}

fn status(ctx: &Ctx, picked: &Picked, asked: &[String], json: bool) -> Result<()> {
    let rows = service::rows(ctx, asked)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&rows)?);
    } else {
        println!("workspace {} ({})", picked.ws.name, picked.reason);
        let width = std::env::var("COLUMNS")
            .ok()
            .and_then(|c| c.parse().ok())
            .unwrap_or(120);
        print!("{}", report::table(&rows, width));
    }
    Ok(())
}

/// Starts each name that is not running. One failure does not stop the rest; any failure makes
/// the command fail at the end.
fn start_missing(ctx: &Ctx, names: &[String], args: &StartArgs) -> Result<()> {
    let mut failed = 0;
    for (name, result) in service::start(ctx, names, args)? {
        match result {
            Ok(false) => println!("{name} already runs"),
            Ok(true) => println!("{name} started"),
            Err(e) => {
                eprintln!(
                    "{name} not started: {}",
                    display_safe(&format!("{e:#}"), true)
                );
                failed += 1;
            }
        }
    }
    if failed > 0 {
        bail!("{failed} of {} not started", names.len());
    }
    Ok(())
}

fn open(
    ctx: &Ctx,
    workspace: &str,
    names: Vec<String>,
    panels: Option<usize>,
    split: bool,
    tabs: bool,
    here: bool,
) -> Result<()> {
    let names = if names.is_empty() {
        let running = service::running(ctx)?;
        match panels {
            Some(n) => running.into_iter().take(n).collect(),
            None => running,
        }
    } else {
        for name in &names {
            kinds::require_kind(&ctx.config, name)?;
        }
        names
    };
    if names.is_empty() {
        bail!("no agent is running. Start some with: {APP} up claude 2");
    }
    let exe = std::env::current_exe().with_context(|| format!("finding the {APP} binary"))?;
    let child = views::Child {
        exe: &exe,
        workspace,
    };
    if tabs {
        let how = views::detect(&views::TermEnv::from_env())?;
        for name in &names {
            if !ctx.tmux.has_session(name)? {
                bail!("{name} is not running. Start it with: {APP} start {name}");
            }
        }
        return views::open_tabs(&how, &child, &names);
    }
    if here || (!split && names.len() == 1) {
        let [name] = &names[..] else {
            bail!("--here opens one agent; use --split for {}", names.len());
        };
        return guide::attach(&ctx.tmux, name, views::theme(&ctx.config));
    }
    let theme = views::theme(&ctx.config);
    views::build_split(&ctx.tmux, &theme, &child, &names)?;
    guide::attach(&ctx.tmux, views::VIEW, theme)
}

/// Never fails: tmux shows whatever this prints in a pane border, every few seconds.
fn title(ctx: &Ctx, name: &str) {
    let state = service::rows(ctx, &[name.to_string()])
        .ok()
        .and_then(|mut rows| rows.pop());
    match state {
        Some(s) => print!("{}", views::title(&s, &views::theme(&ctx.config))),
        None => print!(" {name} "),
    }
}

/// `pitwall diff`: needs no tmux server, only the assignment record or the `[github]` section.
fn diff(
    ws: &Workspace,
    name: Option<&str>,
    pr: Option<u64>,
    stat: bool,
    owned: bool,
    json: bool,
) -> Result<()> {
    let (review, notes) = match (name, pr) {
        (_, Some(n)) => github::diff::pr(&Config::load_from(&ws.config)?, &ws.state_dir, n, owned)?,
        (Some(name), None) => (github::diff::agent(&ws.state_dir, name, owned)?, Vec::new()),
        (None, None) => bail!("name an agent or pass --pr N"),
    };
    for note in notes {
        eprintln!("{APP}: {}", display_safe(&note, true));
    }
    if json {
        println!("{}", github::diff::to_json(&review)?);
    } else {
        print!("{}", github::diff::render(&review, stat));
    }
    Ok(())
}

/// `assign <agent> --issue N`: the plan on stderr, then `--dry-run` prints the brief and stops;
/// otherwise an issue by an author without write access needs `--untrusted`, and the person says
/// yes with `--yes` or at the prompt.
fn assign_issue(
    ctx: &Ctx,
    ws: &Workspace,
    labels_path: &Path,
    name: &str,
    number: u64,
    flags: &IssueFlags,
) -> Result<()> {
    // Before the plan, so an agent's pane gets no fetch and no brief either: `--yes` is no
    // person's yes there, and an agent must not hand itself or another agent an issue.
    let tmux = env::var("TMUX").ok();
    let pane = env::var("TMUX_PANE").ok();
    if let Some(agent) = github::confirm::agent_pane(ctx, tmux.as_deref(), pane.as_deref())? {
        bail!(
            "issues are assigned by a person, not from an agent's pane (this is {agent}'s pane); \
             nothing assigned"
        );
    }
    let opts = github::issue::Options {
        base: flags.base.clone(),
        kind: flags.kind.clone(),
        owns: flags.owns.clone(),
    };
    let plan = service::plan_issue(
        ctx,
        &ws.state_dir,
        &ws.name,
        name,
        number,
        &opts,
        flags.keep_context,
    )?;
    eprintln!("{}", display_safe(&plan.text(name), true));
    if flags.dry_run {
        print!("{}", display_safe(&plan.prepared.brief.text, true));
        return Ok(());
    }
    if !plan.trusted() {
        check_untrusted(number, flags.untrusted.as_deref(), &plan.version())?;
    }
    confirm(flags.yes)?;
    let (brief, paste) = service::run_issue(ctx, labels_path, &ws.state_dir, name, &plan)?;
    if let Some(note) = paste.note(name) {
        eprintln!("{APP}: {note}");
    }
    println!("{name} has issue #{number} ({})", brief.display());
    Ok(())
}

/// `--untrusted` must name `version`, the one the plan prints: the update time and a digest of
/// the text. An update time alone is the form before the digest, which says so rather than claim
/// the issue changed.
fn check_untrusted(number: u64, given: Option<&str>, version: &str) -> Result<()> {
    match given {
        Some(v) if v == version => Ok(()),
        Some(v) if !v.is_empty() && !v.contains('+') => bail!(
            "--untrusted takes the version the plan prints, the update time and a digest of the \
             text, not the update time alone: read the brief with --dry-run, then pass \
             --untrusted {version}. Nothing assigned"
        ),
        Some(_) => bail!(
            "issue #{number} is now at version {version}, not the one --untrusted names: it \
             changed since it was read. Read the brief again with --dry-run. Nothing assigned"
        ),
        None => bail!(
            "issue #{number}'s author has no write access, so its text is untrusted: read the \
             brief with --dry-run, then pass --untrusted {version} to assign this version. \
             Nothing assigned"
        ),
    }
}

/// `--yes`, else `[y/N]` on a terminal, else a refusal.
fn confirm(yes: bool) -> Result<()> {
    use std::io::{BufRead, IsTerminal, Write};
    if yes {
        return Ok(());
    }
    let stdin = std::io::stdin();
    if !stdin.is_terminal() {
        bail!("no terminal to confirm on: pass --yes to go ahead. Nothing assigned");
    }
    eprint!("Go ahead? [y/N] ");
    std::io::stderr().flush()?;
    let mut answer = String::new();
    stdin.lock().read_line(&mut answer)?;
    if !matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
        bail!("not confirmed: nothing assigned");
    }
    Ok(())
}

/// The panel polls as often.
const WATCH_POLL: std::time::Duration = std::time::Duration::from_secs(2);

fn print_events(ws: &Workspace, json: bool) -> Result<()> {
    let log = events::load(&events::path(&ws.state_dir))?;
    if json {
        #[derive(serde::Serialize)]
        struct Log<'a> {
            workspace: &'a str,
            events: Vec<events::Event>,
        }
        let doc = Log {
            workspace: &ws.name,
            events: log,
        };
        println!("{}", serde_json::to_string_pretty(&doc)?);
        return Ok(());
    }
    let now = std::time::SystemTime::now();
    for e in log {
        let at = std::time::UNIX_EPOCH + std::time::Duration::from_secs(e.at);
        println!(
            "{:>4} ago  {}",
            pitwall::tui::render::ago(now, at),
            e.line()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::check_untrusted;

    const VERSION: &str = "2026-12-01T10:00:00Z+0123456789abcdef";

    #[test]
    fn untrusted_takes_the_version_the_plan_prints() {
        assert!(check_untrusted(42, Some(VERSION), VERSION).is_ok());
        let err = |given| check_untrusted(42, given, VERSION).unwrap_err().to_string();
        // The update time alone, as before the digest: no claim that the issue changed.
        let old = err(Some("2026-12-01T10:00:00Z"));
        assert!(old.contains("not the update time alone"), "{old}");
        assert!(!old.contains("changed"), "{old}");
        let other = err(Some("2026-12-01T10:05:00Z+0123456789abcdef"));
        assert!(other.contains("it changed since it was read"), "{other}");
        assert!(err(None).contains(&format!("pass --untrusted {VERSION} ")));
    }
}
