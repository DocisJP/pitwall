//! The panel's state and what keys and clicks do to it. No terminal and no tmux here: a key
//! changes the state and may return an `Action` for the event loop to carry out, so every key
//! is testable without a screen.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime};

use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};

use crate::kinds::{self, Clear, StartArgs};
pub use crate::service::Verb;
use crate::state::{AgentState, State};

/// What the poll thread is asked to do. It owns the only `Ctx`, so every tmux change goes there.
#[derive(Debug, Clone, PartialEq)]
pub enum Request {
    Refresh,
    Start {
        names: Vec<String>,
        args: StartArgsEq,
    },
    /// One verb on several agents; each one's result is reported.
    Act {
        verb: Verb,
        names: Vec<String>,
    },
    Label {
        name: String,
        text: String,
    },
}

/// `StartArgs` for a request, comparable in tests.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StartArgsEq {
    pub dir: Option<PathBuf>,
    pub model: Option<String>,
}

impl From<&StartArgsEq> for StartArgs {
    fn from(a: &StartArgsEq) -> Self {
        Self {
            dir: a.dir.clone(),
            model: a.model.clone(),
            ..Self::default()
        }
    }
}

/// What the event loop does for a key: things that need the terminal, or a request.
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    Quit,
    Attach(String),
    Split(Vec<String>),
    Tabs(Vec<String>),
    Request(Request),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Field {
    Kind,
    Count,
    Dir,
    Model,
}

/// The new-agents popup. Only some kinds ask for a model.
#[derive(Debug, Clone, PartialEq)]
pub struct NewForm {
    pub kind: usize,
    pub count: String,
    pub dir: String,
    pub model: String,
    pub field: Field,
}

impl Default for NewForm {
    fn default() -> Self {
        Self {
            kind: 0,
            count: String::new(),
            dir: String::new(),
            model: String::new(),
            field: Field::Count,
        }
    }
}

impl NewForm {
    pub fn fields(&self, kinds: &[KindChoice]) -> &'static [Field] {
        if kinds.get(self.kind).is_some_and(|k| k.model_in_form) {
            &[Field::Kind, Field::Count, Field::Dir, Field::Model]
        } else {
            &[Field::Kind, Field::Count, Field::Dir]
        }
    }

    fn step(&self, kinds: &[KindChoice], by: isize) -> Field {
        let fields = self.fields(kinds);
        let at = fields.iter().position(|f| *f == self.field).unwrap_or(0);
        let n = fields.len();
        let shift = by.unsigned_abs() % n;
        let next = if by < 0 { at + n - shift } else { at + shift };
        fields[next % n]
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Popup {
    Confirm {
        verb: Verb,
        names: Vec<String>,
    },
    New(NewForm),
    Label {
        name: String,
        text: String,
    },
    Help,
    /// Space: every action with its key, which-key style.
    Leader,
}

/// One action as the leader menu and the footer show it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Entry {
    pub key: &'static str,
    pub word: &'static str,
}

/// Every action, in the leader menu's order. The footer shows the first five.
pub const ENTRIES: &[Entry] = &[
    Entry {
        key: "⏎",
        word: "attach",
    },
    Entry {
        key: "s",
        word: "split",
    },
    Entry {
        key: "n",
        word: "new",
    },
    Entry {
        key: "c",
        word: "clear",
    },
    Entry {
        key: "q",
        word: "quit",
    },
    Entry {
        key: "t",
        word: "tabs",
    },
    Entry {
        key: "r",
        word: "restart",
    },
    Entry {
        key: "x",
        word: "stop",
    },
    Entry {
        key: "m",
        word: "mark",
    },
    Entry {
        key: "L",
        word: "label",
    },
    Entry {
        key: "/",
        word: "filter",
    },
    Entry {
        key: "l",
        word: "detail",
    },
    Entry {
        key: "?",
        word: "help",
    },
];

impl App {
    /// Whether an entry applies to the selected agent; the leader greys the rest.
    pub fn offered(&self, entry: &Entry) -> bool {
        let Some(r) = self.current() else {
            return matches!(entry.word, "new" | "quit" | "filter" | "help");
        };
        let kind = self.kind_of(r);
        match entry.word {
            "attach" => r.state != State::Stopped,
            "clear" => self.clear_of(r).is_some(),
            "restart" => kind.is_some_and(|k| k.restart),
            _ => true,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Message {
    pub text: String,
    pub error: bool,
}

/// A configured kind, for the new-agents popup.
#[derive(Debug, Clone, PartialEq)]
pub struct KindChoice {
    /// The table's name, which its agents' rows carry: `claude`, `generic.aider`.
    pub name: String,
    pub prefix: String,
    pub clear: Option<Clear>,
    pub restart: bool,
    pub model_in_form: bool,
}

#[derive(Debug)]
pub struct App {
    pub rows: Vec<AgentState>,
    /// When the last snapshot came, `None` until the first.
    pub read_at: Option<SystemTime>,
    /// Index into `visible()`.
    pub selected: usize,
    /// Set by the renderer: the first visible row, so a click maps to a row.
    pub offset: usize,
    pub marked: BTreeSet<String>,
    pub filter: String,
    pub filtering: bool,
    pub detail_tall: bool,
    pub popup: Option<Popup>,
    pub message: Option<Message>,
    pub busy: bool,
    pub kinds: Vec<KindChoice>,
    /// The agents with a name and a command of their own, which have no clear.
    pub named: BTreeSet<String>,
    /// The spinner frame, advanced by the event loop while something works.
    pub frame: usize,
    pub now: SystemTime,
    last_click: Option<(usize, Instant)>,
    /// How to come back from an attach, for the detail pane: `Ctrl-B d or F12`.
    pub back_keys: String,
    /// The `pitwall` file on disk is not the one this panel runs: it was installed again since.
    pub outdated: bool,
    /// The workspace shown, named in the header. Empty shows none.
    pub workspace: String,
}

const DOUBLE_CLICK: Duration = Duration::from_millis(400);

impl App {
    pub fn new(kinds: Vec<KindChoice>, now: SystemTime) -> Self {
        Self {
            rows: Vec::new(),
            read_at: None,
            selected: 0,
            offset: 0,
            marked: BTreeSet::new(),
            filter: String::new(),
            filtering: false,
            detail_tall: false,
            popup: None,
            message: None,
            busy: false,
            kinds,
            named: BTreeSet::new(),
            frame: 0,
            now,
            last_click: None,
            back_keys: "Ctrl-B d or F12".into(),
            outdated: false,
            workspace: String::new(),
        }
    }

    /// The configured kinds, in `KINDS` order.
    pub fn kind_choices(config: &crate::config::Config) -> Vec<KindChoice> {
        kinds::KINDS
            .iter()
            .flat_map(|k| {
                (k.tables)(config).into_iter().map(|t| KindChoice {
                    name: t.name,
                    prefix: t.prefix.to_string(),
                    clear: t.clear,
                    restart: k.restart.is_some(),
                    model_in_form: t.model_in_form,
                })
            })
            .collect()
    }

    fn kind_of(&self, row: &AgentState) -> Option<&KindChoice> {
        self.kinds.iter().find(|k| k.name == row.kind)
    }

    fn clear_of(&self, row: &AgentState) -> Option<&Clear> {
        if self.named.contains(&row.name) {
            return None;
        }
        self.kind_of(row)?.clear.as_ref()
    }

    /// What a clear of `names` does, each way once: they may be of several kinds.
    pub fn clear_plan(&self, names: &[String]) -> String {
        let mut ways: Vec<String> = Vec::new();
        for row in self.rows.iter().filter(|r| names.contains(&r.name)) {
            if let Some(way) = self.clear_of(row).map(Clear::plan)
                && !ways.contains(&way)
            {
                ways.push(way);
            }
        }
        ways.join(" or ")
    }

    pub fn visible(&self) -> Vec<&AgentState> {
        let f = self.filter.to_lowercase();
        self.rows
            .iter()
            .filter(|r| {
                f.is_empty()
                    || r.name.to_lowercase().contains(&f)
                    || r.on
                        .as_deref()
                        .is_some_and(|o| o.to_lowercase().contains(&f))
            })
            .collect()
    }

    pub fn current(&self) -> Option<&AgentState> {
        self.visible().get(self.selected).copied()
    }

    /// Takes a new snapshot and keeps the selection on the same agent where it still shows.
    pub fn set_rows(&mut self, rows: Vec<AgentState>, at: SystemTime) {
        let name = self.current().map(|r| r.name.clone());
        self.rows = rows;
        self.read_at = Some(at);
        self.marked
            .retain(|m| self.rows.iter().any(|r| &r.name == m));
        let visible = self.visible();
        self.selected = name
            .and_then(|n| visible.iter().position(|r| r.name == n))
            .unwrap_or(self.selected)
            .min(visible.len().saturating_sub(1));
    }

    pub fn working(&self) -> bool {
        self.rows.iter().any(|r| r.state == State::Working)
    }

    pub fn info(&mut self, text: impl Into<String>) {
        self.message = Some(Message {
            text: text.into(),
            error: false,
        });
    }

    pub fn error(&mut self, text: impl Into<String>) {
        self.message = Some(Message {
            text: text.into(),
            error: true,
        });
    }

    /// The marked agents, else the selected one.
    fn targets(&self) -> Vec<String> {
        if self.marked.is_empty() {
            self.current()
                .map(|r| vec![r.name.clone()])
                .unwrap_or_default()
        } else {
            self.rows
                .iter()
                .filter(|r| self.marked.contains(&r.name))
                .map(|r| r.name.clone())
                .collect()
        }
    }

    fn running(&self, names: Vec<String>) -> Vec<String> {
        names
            .into_iter()
            .filter(|n| {
                self.rows
                    .iter()
                    .any(|r| &r.name == n && r.state != State::Stopped)
            })
            .collect()
    }

    fn select(&mut self, delta: isize) {
        let len = self.visible().len();
        if len == 0 {
            self.selected = 0;
            return;
        }
        self.selected = self.selected.saturating_add_signed(delta).min(len - 1);
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> Option<Action> {
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            return Some(Action::Quit);
        }
        // Ctrl-B is tmux's prefix and reaches the panel around an attach; Ctrl and Alt keys
        // must not pass for their plain letter.
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return None;
        }
        if let Some(popup) = self.popup.take() {
            return self.popup_key(popup, key);
        }
        if self.filtering {
            self.filter_key(key);
            return None;
        }
        match key.code {
            KeyCode::Char('q') => return Some(Action::Quit),
            KeyCode::Esc if !self.filter.is_empty() => {
                self.filter.clear();
                self.selected = 0;
            }
            KeyCode::Esc if !self.marked.is_empty() => self.marked.clear(),
            KeyCode::Esc => return Some(Action::Quit),
            KeyCode::Char('j') | KeyCode::Down => self.select(1),
            KeyCode::Char('k') | KeyCode::Up => self.select(-1),
            KeyCode::PageDown => self.select(10),
            KeyCode::PageUp => self.select(-10),
            KeyCode::Char('g') | KeyCode::Home => self.selected = 0,
            KeyCode::Char('G') | KeyCode::End => self.select(isize::MAX),
            KeyCode::Char(' ') => self.popup = Some(Popup::Leader),
            KeyCode::Char('m') => {
                if let Some(name) = self.current().map(|r| r.name.clone()) {
                    if !self.marked.remove(&name) {
                        self.marked.insert(name);
                    }
                    self.select(1);
                }
            }
            KeyCode::Enter | KeyCode::Char('a') => return self.attach_current(),
            KeyCode::Char('s') => return self.view(Action::Split, "split"),
            KeyCode::Char('t') => return self.view(Action::Tabs, "tabs"),
            KeyCode::Char('n') => match self.kinds.is_empty() {
                true => self.error("no kind is in the config"),
                false => self.popup = Some(Popup::New(NewForm::default())),
            },
            KeyCode::Char('L') => {
                if let Some(r) = self.current() {
                    let (name, text) = (r.name.clone(), r.on.clone().unwrap_or_default());
                    self.popup = Some(Popup::Label { name, text });
                }
            }
            KeyCode::Char('c') => self.confirm(Verb::Clear),
            KeyCode::Char('r') => self.confirm(Verb::Restart),
            KeyCode::Char('x') => self.confirm(Verb::Stop),
            KeyCode::Char('l') => self.detail_tall = !self.detail_tall,
            KeyCode::Char('/') => self.filtering = true,
            KeyCode::Char('?') => self.popup = Some(Popup::Help),
            _ => {}
        }
        None
    }

    fn attach_current(&mut self) -> Option<Action> {
        let r = self.current()?;
        if r.state == State::Stopped {
            let name = r.name.clone();
            self.error(format!("{name} is not running; n starts agents"));
            return None;
        }
        Some(Action::Attach(r.name.clone()))
    }

    fn view(&mut self, make: fn(Vec<String>) -> Action, what: &str) -> Option<Action> {
        let mut names = self.targets();
        // Split with nothing marked shows every running agent, as `pitwall open` does.
        if self.marked.is_empty() && what == "split" {
            names = self.rows.iter().map(|r| r.name.clone()).collect();
        }
        let running = self.running(names);
        if running.is_empty() {
            self.error(format!("{what}: no running agent to show"));
            return None;
        }
        Some(make(running))
    }

    fn confirm(&mut self, verb: Verb) {
        let names = self.targets();
        if names.is_empty() {
            return;
        }
        let not_offered: Vec<String> = names
            .iter()
            .filter_map(|n| self.rows.iter().find(|r| &r.name == n))
            .filter(|r| {
                let kind = self.kind_of(r);
                match verb {
                    Verb::Clear => kind.is_some() && self.clear_of(r).is_none(),
                    Verb::Restart => kind.is_some_and(|k| !k.restart),
                    Verb::Stop => false,
                }
            })
            .map(|r| match self.named.contains(&r.name) {
                true => r.name.clone(),
                false => format!("{} agents", r.kind),
            })
            .collect();
        if let Some(whom) = not_offered.first() {
            self.error(format!("{} is not offered for {whom}", verb.word()));
            return;
        }
        self.popup = Some(Popup::Confirm { verb, names });
    }

    fn filter_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Enter => self.filtering = false,
            KeyCode::Esc => {
                self.filtering = false;
                self.filter.clear();
            }
            KeyCode::Backspace => {
                self.filter.pop();
            }
            KeyCode::Char(c) => self.filter.push(c),
            _ => {}
        }
        self.selected = 0;
    }

    /// The popup was taken out of `self.popup`; it goes back unless the key closes it.
    fn popup_key(&mut self, popup: Popup, key: KeyEvent) -> Option<Action> {
        match popup {
            Popup::Help => None,
            // The leader closes on esc or a second space; any other key is the action it names.
            Popup::Leader => match key.code {
                KeyCode::Esc | KeyCode::Char(' ') => None,
                _ => self.handle_key(key),
            },
            Popup::Confirm { verb, names } => match key.code {
                KeyCode::Char('y') | KeyCode::Enter => {
                    self.marked.clear();
                    self.busy = true;
                    Some(Action::Request(Request::Act { verb, names }))
                }
                KeyCode::Char('n') | KeyCode::Esc => None,
                _ => {
                    self.popup = Some(Popup::Confirm { verb, names });
                    None
                }
            },
            Popup::Label { name, mut text } => match key.code {
                KeyCode::Enter => {
                    self.busy = true;
                    Some(Action::Request(Request::Label {
                        name,
                        text: text.trim().to_string(),
                    }))
                }
                KeyCode::Esc => None,
                code => {
                    edit(&mut text, code);
                    self.popup = Some(Popup::Label { name, text });
                    None
                }
            },
            Popup::New(mut form) => {
                match key.code {
                    KeyCode::Esc => return None,
                    KeyCode::Enter => return self.submit_new(form),
                    KeyCode::Tab | KeyCode::Down => form.field = form.step(&self.kinds, 1),
                    KeyCode::BackTab | KeyCode::Up => form.field = form.step(&self.kinds, -1),
                    KeyCode::Left | KeyCode::Right | KeyCode::Char(' ')
                        if form.field == Field::Kind =>
                    {
                        form.kind = (form.kind + 1) % self.kinds.len().max(1);
                    }
                    KeyCode::Char(c) if form.field == Field::Count && !c.is_ascii_digit() => {}
                    code => match form.field {
                        Field::Kind => {}
                        Field::Count => edit(&mut form.count, code),
                        Field::Dir => edit(&mut form.dir, code),
                        Field::Model => edit(&mut form.model, code),
                    },
                }
                self.popup = Some(Popup::New(form));
                None
            }
        }
    }

    /// The next `count` agent names for `prefix` that are not currently running, filling stopped
    /// gaps before advancing past the highest number.
    pub fn next_new_names(&self, prefix: &str, count: u32) -> Vec<String> {
        let want = count.min(100) as usize;
        let mut out = Vec::with_capacity(want);
        let mut i: u32 = 1;
        while out.len() < want {
            let candidate = format!("{prefix}{i}");
            let is_running = self
                .rows
                .iter()
                .any(|r| r.name == candidate && r.state != State::Stopped);
            if !is_running {
                out.push(candidate);
            }
            let Some(next) = i.checked_add(1) else {
                break;
            };
            i = next;
        }
        out
    }

    fn submit_new(&mut self, form: NewForm) -> Option<Action> {
        let choice = self.kinds.get(form.kind)?.clone();
        let fail = |app: &mut Self, form: NewForm, why: String| {
            app.popup = Some(Popup::New(form));
            app.error(why);
            None
        };
        let n: u32 = match form.count.parse() {
            Ok(n) if (1..=20).contains(&n) => n,
            _ => {
                let p = &choice.prefix;
                return fail(self, form, format!("how many: 1 to 20 ({p}1 to {p}20)"));
            }
        };
        let path = |text: &str| {
            let text = text.trim();
            (!text.is_empty()).then(|| PathBuf::from(expand_tilde(text)))
        };
        let model = form.model.trim();
        let args = StartArgsEq {
            dir: path(&form.dir),
            model: (!model.is_empty()).then(|| model.to_string()),
        };
        let names = self.next_new_names(&choice.prefix, n);
        self.busy = true;
        Some(Action::Request(Request::Start { names, args }))
    }

    /// A click on a table row selects it; a second click on it soon after attaches.
    /// `first_row` is the screen row of the table's first data row, `rows` how many show.
    pub fn handle_mouse(
        &mut self,
        ev: MouseEvent,
        first_row: u16,
        rows: u16,
        now: Instant,
    ) -> Option<Action> {
        if self.popup.is_some() {
            return None;
        }
        match ev.kind {
            MouseEventKind::ScrollDown => self.select(1),
            MouseEventKind::ScrollUp => self.select(-1),
            MouseEventKind::Down(MouseButton::Left) => {
                if ev.row < first_row || ev.row >= first_row + rows {
                    return None;
                }
                let index = self.offset + usize::from(ev.row - first_row);
                if index >= self.visible().len() {
                    return None;
                }
                self.selected = index;
                let double = self
                    .last_click
                    .is_some_and(|(i, at)| i == index && now.duration_since(at) < DOUBLE_CLICK);
                self.last_click = Some((index, now));
                if double {
                    self.last_click = None;
                    return self.attach_current();
                }
            }
            _ => {}
        }
        None
    }
}

fn edit(text: &mut String, code: KeyCode) {
    match code {
        KeyCode::Backspace => {
            text.pop();
        }
        KeyCode::Char(c) => text.push(c),
        _ => {}
    }
}

fn expand_tilde(path: &str) -> String {
    let Some(home) = std::env::var("HOME").ok().filter(|h| !h.is_empty()) else {
        return path.to_string();
    };
    if path == "~" {
        return home;
    }
    match path.strip_prefix("~/") {
        Some(rest) => format!("{home}/{rest}"),
        None => path.to_string(),
    }
}
