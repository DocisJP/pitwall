//! The panel: `pitwall` with no command. A poll thread owns the only `Ctx`, reads every agent each
//! `POLL` and carries out what the panel asks, so the screen never waits on tmux or a
//! transcript. The screen is drawn only when something changed.

pub mod app;
pub mod render;
pub mod theme;

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result};
use ratatui::DefaultTerminal;
use ratatui::crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyEventKind,
};
use ratatui::crossterm::terminal::{self, EnterAlternateScreen, LeaveAlternateScreen};
use ratatui::crossterm::{SynchronizedUpdate, execute};

use self::app::{Action, App, Request, Verb};
use self::theme::Theme;
use crate::app::APP;
use crate::config::Config;
use crate::guide::{self, Guide};
use crate::kinds::Ctx;
use crate::labels::Labels;
use crate::palette::Selection;
use crate::state::AgentState;
use crate::tmux::Tmux;
use crate::workspace::{self, Workspace};
use crate::{service, views};

const POLL: Duration = Duration::from_secs(2);
const SPIN: Duration = Duration::from_millis(100);

/// What the poll thread tells the screen.
enum Update {
    Snapshot(Result<Vec<AgentState>, String>, SystemTime),
    Done(Result<String, String>),
    /// Something the poll thread could not do, shown without touching the rows.
    Problem(String),
}

/// What the screen needs to carry out an attach, a split or tabs.
struct Here {
    tmux: Tmux,
    exe: PathBuf,
    workspace: String,
    /// The workspace's theme, for the view's borders and the way-back line.
    view_theme: Selection,
    /// The `pitwall` file as it was when the panel started, to notice a newer install.
    started_as: Option<Stamp>,
}

impl Here {
    fn child(&self) -> views::Child<'_> {
        views::Child {
            exe: &self.exe,
            workspace: &self.workspace,
        }
    }
}

/// What identifies one build of the `pitwall` file: its size and when it was written.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Stamp {
    len: u64,
    modified: SystemTime,
}

pub fn stamp(path: &Path) -> Option<Stamp> {
    let m = std::fs::metadata(path).ok()?;
    Some(Stamp {
        len: m.len(),
        modified: m.modified().ok()?,
    })
}

/// Whether the file at `path` is no longer the build the panel started from. A file that is gone
/// or unreadable counts as changed: an install replaces it.
pub fn outdated(path: &Path, started_as: Option<Stamp>) -> bool {
    started_as.is_some_and(|was| stamp(path) != Some(was))
}

/// A guide younger than this is not taken down: its client may not have arrived yet.
const GUIDE_GRACE: u64 = 3;

/// Runs the panel on one workspace: its socket, its labels, the config read from its file.
pub fn run(workspace: &Workspace, config: &Config) -> Result<()> {
    let labels_path = Labels::path(&workspace.state_dir);
    let tmux = workspace::connect(workspace)?;
    let theme = Theme::detect(&config.theme)?;
    let (req_tx, req_rx) = mpsc::channel();
    let (up_tx, up_rx) = mpsc::channel();
    {
        let (config, tmux) = (config.clone(), tmux.clone());
        thread::spawn(move || {
            poll(
                Ctx::new(config, tmux, Labels::default()),
                &labels_path,
                &req_rx,
                &up_tx,
            )
        });
    }
    let mut app = App::new(App::kind_choices(config), SystemTime::now());
    app.workspace = workspace.name.clone();
    // Without a tmux server there is nothing to attach to yet; the default label stands.
    if let Ok(g) = Guide::new(&tmux, tmux.is_current_server(), views::theme(config)) {
        app.back_keys = g.back_keys();
    }
    let exe = std::env::current_exe().with_context(|| format!("finding the {APP} binary"))?;
    let here = Here {
        tmux,
        started_as: stamp(&exe),
        exe,
        workspace: workspace.name.clone(),
        view_theme: views::theme(config),
    };
    let mut terminal = ratatui::init();
    let result = execute!(io::stdout(), EnableMouseCapture)
        .context("turning on the mouse")
        .and_then(|()| ui(&mut terminal, &mut app, &theme, &here, &req_tx, &up_rx));
    let mouse = execute!(io::stdout(), DisableMouseCapture).context("turning off the mouse");
    ratatui::restore();
    result.and(mouse)
}

fn ui(
    terminal: &mut DefaultTerminal,
    app: &mut App,
    theme: &Theme,
    here: &Here,
    requests: &Sender<Request>,
    updates: &Receiver<Update>,
) -> Result<()> {
    let mut dirty = true;
    let mut spun = Instant::now();
    let mut second = 0;
    loop {
        while let Ok(update) = updates.try_recv() {
            apply(app, update);
            dirty = true;
        }
        let now = SystemTime::now();
        let this_second = now
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        if this_second != second {
            second = this_second;
            app.outdated = outdated(&here.exe, here.started_as);
            dirty = true;
        }
        if (app.working() || app.busy) && spun.elapsed() >= SPIN {
            app.frame = app.frame.wrapping_add(1);
            spun = Instant::now();
            dirty = true;
        }
        if dirty {
            app.now = now;
            io::stdout()
                .sync_update(|_| terminal.draw(|f| render::draw(f, app, theme)))
                .context("drawing")??;
            dirty = false;
        }
        if !event::poll(SPIN / 2).context("reading the terminal")? {
            continue;
        }
        let action = match event::read().context("reading the terminal")? {
            Event::Key(key) if key.kind == KeyEventKind::Press => {
                app.message = None;
                app.handle_key(key)
            }
            Event::Mouse(mouse) => {
                let size = terminal.size().context("reading the terminal size")?;
                let a = render::areas(size.into(), app.detail_tall);
                app.handle_mouse(mouse, a.first_row(), a.row_count(), Instant::now())
            }
            _ => None,
        };
        dirty = true;
        let Some(action) = action else { continue };
        match action {
            Action::Quit => return Ok(()),
            Action::Request(r) => requests.send(r).context("the poll thread ended")?,
            Action::Attach(name) => {
                if let Err(e) = guided(terminal, here, &name) {
                    app.error(format!("{e:#}"));
                }
            }
            Action::Split(names) => {
                let shown = names.len();
                let done = views::build_split(&here.tmux, &here.view_theme, &here.child(), &names)
                    .and_then(|()| guided(terminal, here, views::VIEW));
                match done {
                    Ok(()) => app.info(format!("split of {shown} in tmux session {}", views::VIEW)),
                    Err(e) => app.error(format!("{e:#}")),
                }
            }
            Action::Tabs(names) => {
                let done = views::detect(&views::TermEnv::from_env())
                    .and_then(|how| views::open_tabs(&how, &here.child(), &names));
                match done {
                    Ok(()) => app.info(format!("opened {} tabs", names.len())),
                    Err(e) => app.error(format!("{e:#}")),
                }
            }
        }
    }
}

/// Attaches with the way back shown on the session. Outside tmux the attach returns when the
/// user is back, so the guide comes off at once; inside tmux the poll takes it off once no
/// client is left on the session.
fn guided(terminal: &mut DefaultTerminal, here: &Here, name: &str) -> Result<()> {
    let inside = here.tmux.is_current_server();
    let g = Guide::new(&here.tmux, inside, here.view_theme)?;
    g.put(&here.tmux, name)?;
    let attached = away(terminal, inside, || views::attach(&here.tmux, name));
    // A failed attach says more than the cleanup after it, so its error comes first.
    let taken = if g.inside && attached.is_ok() {
        Ok(())
    } else {
        guide::take_if_unattached(&here.tmux, name).map(drop)
    };
    attached.and(taken)
}

/// Hands the terminal to `f` (a tmux attach) and takes it back after. Inside the same tmux server
/// an attach is a `switch-client` that returns at once and the panel's own pane stays as it is.
fn away(
    terminal: &mut DefaultTerminal,
    inside: bool,
    f: impl FnOnce() -> Result<()>,
) -> Result<()> {
    if inside {
        return f();
    }
    let mut out = io::stdout();
    execute!(out, DisableMouseCapture, LeaveAlternateScreen).context("leaving the panel")?;
    terminal::disable_raw_mode().context("leaving the panel")?;
    out.flush().context("leaving the panel")?;
    let result = f();
    terminal::enable_raw_mode().context("coming back to the panel")?;
    execute!(out, EnterAlternateScreen, EnableMouseCapture).context("coming back to the panel")?;
    terminal.clear().context("coming back to the panel")?;
    result
}

fn apply(app: &mut App, update: Update) {
    match update {
        Update::Snapshot(Ok(rows), at) => app.set_rows(rows, at),
        Update::Snapshot(Err(e), _) => app.error(e),
        Update::Done(result) => {
            app.busy = false;
            match result {
                Ok(text) => app.info(text),
                Err(text) => app.error(text),
            }
        }
        Update::Problem(text) => app.error(text),
    }
}

fn poll(mut ctx: Ctx, labels_path: &Path, requests: &Receiver<Request>, updates: &Sender<Update>) {
    loop {
        if let Err(e) = guide::take_stale(&ctx.tmux, GUIDE_GRACE) {
            let problem = format!("the way-back line could not be taken off: {e:#}");
            if updates.send(Update::Problem(problem)).is_err() {
                return;
            }
        }
        let rows = read(&mut ctx, labels_path).map_err(|e| format!("{e:#}"));
        if updates
            .send(Update::Snapshot(rows, SystemTime::now()))
            .is_err()
        {
            return;
        }
        let request = match requests.recv_timeout(POLL) {
            Ok(r) => r,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => return,
        };
        let update = match request {
            Request::Refresh => continue,
            other => Update::Done(perform(&ctx, labels_path, &other)),
        };
        if updates.send(update).is_err() {
            return;
        }
    }
}

/// Labels are read again each poll, so a `pitwall label` from another terminal shows.
fn read(ctx: &mut Ctx, labels_path: &Path) -> Result<Vec<AgentState>> {
    service::reload_labels(ctx, labels_path)?;
    service::rows(ctx, &[])
}

/// Carries out one change and says how it went, one clause per agent.
pub fn perform(ctx: &Ctx, labels_path: &Path, request: &Request) -> Result<String, String> {
    let mut ok = Vec::new();
    let mut failed = Vec::new();
    match request {
        Request::Refresh => {}
        Request::Start { names, args } => match service::start(ctx, names, &args.into()) {
            Ok(results) => {
                for (name, result) in results {
                    match result {
                        Ok(true) => ok.push(format!("{name} started")),
                        Ok(false) => ok.push(format!("{name} already runs")),
                        Err(e) => failed.push(format!("{name} not started: {e:#}")),
                    }
                }
            }
            Err(e) => failed.push(format!("{e:#}")),
        },
        Request::Act { verb, names } => {
            for name in names {
                match service::act(ctx, *verb, name) {
                    Ok(()) => ok.push(format!("{name} {}", done(*verb))),
                    Err(e) => failed.push(format!("{name}: {e:#}")),
                }
            }
        }
        Request::Label { name, text } => match service::set_label(ctx, labels_path, name, text) {
            Ok(()) if text.is_empty() => ok.push(format!("{name}: label cleared")),
            Ok(()) => ok.push(format!("{name}: labelled")),
            Err(e) => failed.push(format!("{name}: label not saved: {e:#}")),
        },
    }
    if failed.is_empty() {
        Ok(ok.join(", "))
    } else if ok.is_empty() {
        Err(failed.join("; "))
    } else {
        Err(format!("{}; {}", ok.join(", "), failed.join("; ")))
    }
}

fn done(verb: Verb) -> &'static str {
    match verb {
        Verb::Clear => "/clear typed",
        Verb::Restart => "restarted",
        Verb::Stop => "stopped",
    }
}
