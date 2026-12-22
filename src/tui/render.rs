//! Draws the panel from an `App`. The layout lives in `areas`, which the event loop also uses
//! to map a click to a row, so the two can never disagree.

use std::time::{Duration, SystemTime};

use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{
    Block, Cell, Clear, HighlightSpacing, Padding, Paragraph, Row, Table, TableState, Wrap,
};

use super::app::{App, ENTRIES, Field, Popup, Verb};
use super::theme::Theme;
use crate::app::APP;
use crate::state::{AgentState, Source, State};

pub const MIN_WIDTH: u16 = 60;
pub const MIN_HEIGHT: u16 = 12;

pub struct Areas {
    pub table: Rect,
    pub detail: Rect,
    pub status: Rect,
    pub hints: Rect,
}

impl Areas {
    /// The screen row of the first agent row: below the border and the column header.
    pub fn first_row(&self) -> u16 {
        self.table.y + 2
    }

    pub fn row_count(&self) -> u16 {
        self.table.height.saturating_sub(3)
    }
}

pub fn areas(size: Rect, detail_tall: bool) -> Areas {
    let detail = if detail_tall {
        size.height.saturating_sub(4) / 2 + 2
    } else {
        8
    };
    let [table, detail, status, hints] = Layout::vertical([
        Constraint::Min(5),
        Constraint::Length(detail),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .areas(size);
    Areas {
        table,
        detail,
        status,
        hints,
    }
}

pub fn draw(frame: &mut Frame, app: &mut App, theme: &Theme) {
    let size = frame.area();
    if size.width < MIN_WIDTH || size.height < MIN_HEIGHT {
        let text = format!(
            "{APP} needs {MIN_WIDTH}×{MIN_HEIGHT}; this terminal is {}×{}",
            size.width, size.height
        );
        frame.render_widget(
            Paragraph::new(text)
                .style(theme.muted())
                .wrap(Wrap { trim: true }),
            size,
        );
        return;
    }
    if let Some(style) = theme.base() {
        frame.buffer_mut().set_style(size, style);
    }
    let a = areas(size, app.detail_tall);
    table(frame, app, theme, a.table);
    detail(frame, app, theme, a.detail);
    status(frame, app, theme, a.status);
    hints(frame, theme, a.hints);
    match &app.popup {
        Some(Popup::Leader) => draw_leader(frame, app, theme, size),
        Some(popup) => draw_popup(frame, popup, app, theme, size),
        None => {}
    }
}

/// Which columns fit: the name, state, what it is on and cost always; kind, model and the last
/// message as the width allows.
#[derive(Clone, Copy)]
struct Columns {
    kind: bool,
    model: bool,
    last: bool,
}

fn columns(width: u16) -> Columns {
    Columns {
        kind: width >= 110,
        model: width >= 96,
        last: width >= 80,
    }
}

/// As wide as the longest name, whatever the filter hides, up to what a narrow panel can give.
fn name_width(app: &App) -> u16 {
    let longest = app.rows.iter().map(|r| r.name.chars().count()).max();
    u16::try_from(longest.unwrap_or(0))
        .unwrap_or(u16::MAX)
        .clamp(4, 12)
}

fn table(frame: &mut Frame, app: &mut App, theme: &Theme, area: Rect) {
    let g = &theme.glyphs;
    let right = if app.outdated {
        vec![Span::styled(
            format!(" {APP} was updated: restart with q then {APP} "),
            theme.warning().add_modifier(Modifier::BOLD),
        )]
    } else {
        let read = match app.read_at {
            Some(at) => format!("read {} ago", ago(app.now, at)),
            None => "reading…".into(),
        };
        let mark = match app.read_at {
            Some(_) => theme.state(&State::Working),
            None => theme.muted(),
        };
        vec![
            Span::styled(g.read.0, mark),
            Span::styled(read, theme.muted()),
            Span::styled(g.read.1, theme.bracket()),
        ]
    };
    let mut name = vec![
        Span::styled(g.title.0, theme.bracket()),
        Span::styled(g.name, theme.key()),
    ];
    // The warning needs the room the subtitle would take.
    if !app.outdated {
        name.push(Span::styled(g.subtitle, theme.muted()));
    }
    // Which workspace this is, styled as the panel's own name: two panels side by side must not
    // be told apart by their rows alone.
    if !app.workspace.is_empty() {
        name.push(Span::styled(g.separator, theme.muted()));
        name.push(Span::styled(app.workspace.as_str(), theme.key()));
    }
    name.push(Span::styled(g.title.1, theme.bracket()));
    let block = Block::bordered()
        .border_type(g.border)
        .border_style(theme.border(false))
        .title(mounted(theme, theme.border(false), name))
        .title(mounted(theme, theme.border(false), right).right_aligned());
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let rows = app.visible();
    if rows.is_empty() {
        let text = match (app.read_at, app.filter.is_empty()) {
            (None, _) => "reading the agents…".to_string(),
            (Some(_), false) => format!("no agent matches /{}", app.filter),
            (Some(_), true) => "no agents yet. n starts some".to_string(),
        };
        let y = inner.y + inner.height / 2;
        frame.render_widget(
            Paragraph::new(text)
                .style(theme.muted())
                .alignment(Alignment::Center),
            Rect {
                y,
                height: 1,
                ..inner
            },
        );
        return;
    }

    let c = columns(area.width);
    let mut widths = vec![Constraint::Length(1), Constraint::Length(name_width(app))];
    let mut header = vec!["", "NAME"];
    if c.kind {
        widths.push(Constraint::Length(8));
        header.push("KIND");
    }
    widths.push(Constraint::Length(10));
    header.push("STATE");
    if c.model {
        widths.push(Constraint::Length(16));
        header.push("MODEL");
    }
    widths.push(Constraint::Fill(2));
    header.push("ON");
    if c.last {
        widths.push(Constraint::Fill(3));
        header.push("LAST");
    }
    widths.push(Constraint::Length(7));
    header.push("   COST");

    let body: Vec<Row> = rows
        .iter()
        .map(|r| {
            let text = if r.state == State::Stopped {
                theme.muted()
            } else {
                theme.text()
            };
            let mark = if app.marked.contains(&r.name) {
                Span::styled("◆", theme.key())
            } else if r.note.is_some() || matches!(r.state, State::Unknown(_)) {
                Span::styled("!", theme.warning())
            } else {
                Span::raw(" ")
            };
            let mut cells = vec![
                Cell::from(Line::from(mark)),
                Cell::from(r.name.as_str()).style(text),
            ];
            if c.kind {
                cells.push(Cell::from(r.kind.as_str()).style(theme.muted()));
            }
            cells.push(Cell::from(state_cell(r, app.frame, theme)).style(theme.state(&r.state)));
            if c.model {
                cells.push(Cell::from(r.model.as_deref().unwrap_or("")).style(theme.muted()));
            }
            cells.push(Cell::from(first_line(r.on.as_deref())).style(text));
            if c.last {
                cells.push(Cell::from(first_line(r.last.as_deref())).style(theme.muted()));
            }
            let cost = r.cost.map_or_else(|| "—".to_string(), |c| c.to_string());
            cells.push(Cell::from(Line::from(cost).right_aligned()).style(text));
            Row::new(cells)
        })
        .collect();
    drop(rows);

    let header = header.into_iter().map(|h| {
        // Only the word takes the header style, so an underline stops at its ends.
        let word = h.trim_start();
        Line::from(vec![
            Span::raw(&h[..h.len() - word.len()]),
            Span::styled(word, theme.header()),
        ])
    });
    let table = Table::new(body, widths)
        .header(Row::new(header))
        .column_spacing(1)
        .row_highlight_style(theme.selected())
        .highlight_symbol(Text::from(Span::styled(
            theme.glyphs.selection,
            theme.key(),
        )))
        .highlight_spacing(HighlightSpacing::Always);
    let mut state = TableState::default()
        .with_offset(app.offset)
        .with_selected(Some(app.selected));
    frame.render_stateful_widget(table, inner, &mut state);
    app.offset = state.offset();
}

/// A title on a border, set one border cell in from the corner where the theme mounts it.
fn mounted<'a>(theme: &Theme, style: Style, mut spans: Vec<Span<'a>>) -> Line<'a> {
    if theme.glyphs.mounted {
        let rule = theme.glyphs.border.to_border_set().horizontal_top;
        spans.insert(0, Span::styled(rule, style));
        spans.push(Span::styled(rule, style));
    }
    Line::from(spans)
}

fn state_cell(r: &AgentState, frame: usize, theme: &Theme) -> String {
    let mark = theme.state_mark(&r.state, frame);
    let screen = if r.source == Source::Screen { "*" } else { "" };
    match &r.state {
        State::Working => format!("{mark} working{screen}"),
        State::Waiting => format!("{mark} waiting{screen}"),
        State::Idle => format!("{mark} idle{screen}"),
        State::Stopped => format!("{mark} stopped"),
        State::Unknown(_) => format!("{mark} unknown"),
    }
}

fn first_line(text: Option<&str>) -> &str {
    text.and_then(|t| t.lines().find(|l| !l.trim().is_empty()))
        .map_or("", str::trim)
}

fn detail(frame: &mut Frame, app: &App, theme: &Theme, area: Rect) {
    let g = &theme.glyphs;
    let Some(r) = app.current() else {
        let block = Block::bordered()
            .border_type(g.border)
            .border_style(theme.border(false));
        frame.render_widget(block, area);
        return;
    };
    let part = |text: &str| Span::styled(format!("{}{text}", g.separator), theme.muted());
    let mut title = vec![
        Span::styled(g.pane.0, theme.bracket()),
        Span::styled(r.name.clone(), theme.key()),
        Span::styled(format!("{}{}", g.separator, r.kind), theme.muted()),
    ];
    if let Some(m) = &r.model {
        title.push(part(m));
    }
    if let Some(d) = &r.dir {
        title.push(part(&tilde(&d.to_string_lossy())));
    }
    title.push(Span::styled(g.pane.1, theme.bracket()));
    let attach = if r.state == State::Stopped {
        Line::raw("")
    } else {
        let spans = vec![
            Span::styled(g.pane.0, theme.bracket()),
            Span::styled("⏎", theme.key()),
            Span::styled(
                format!(" attach · {} returns", app.back_keys),
                theme.muted(),
            ),
            Span::styled(g.pane.1, theme.bracket()),
        ];
        mounted(theme, theme.pane_border(), spans).right_aligned()
    };
    let block = Block::bordered()
        .border_type(g.border)
        .border_style(theme.pane_border())
        .title(mounted(theme, theme.pane_border(), title))
        .title_bottom(attach)
        .padding(Padding::horizontal(1));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let label = |s: &'static str| Span::styled(format!("{s:<6}"), theme.muted());
    let mut lines = Vec::new();
    let mut state = vec![
        label("state"),
        Span::styled(r.state.to_string(), theme.state(&r.state)),
    ];
    if let Some(changed) = r.changed {
        state.push(Span::styled(
            format!(" for {}", ago(app.now, changed)),
            theme.muted(),
        ));
    }
    if let Some(c) = r.cost {
        let how = if c.estimate {
            " (estimated from tokens)"
        } else {
            ""
        };
        state.push(Span::styled(
            format!(" · ${:.2}{how}", c.usd),
            theme.muted(),
        ));
    }
    if let Some(n) = r.tokens {
        state.push(Span::styled(format!(" · {n} tokens"), theme.muted()));
    }
    lines.push(Line::from(state));
    if let State::Unknown(why) = &r.state {
        lines.push(Line::from(vec![
            label("why"),
            Span::styled(why.clone(), theme.warning()),
        ]));
    }
    if let Some(note) = &r.note {
        lines.push(Line::from(vec![
            label("note"),
            Span::styled(note.clone(), theme.warning()),
        ]));
    }
    if let Some(on) = &r.on {
        lines.push(Line::from(vec![
            label("on"),
            Span::styled(first_line(Some(on)).to_string(), theme.text()),
        ]));
    }
    if let Some(last) = &r.last {
        let mut first = true;
        for l in last.lines().filter(|l| !l.trim().is_empty()) {
            let head = if first {
                label("last")
            } else {
                Span::raw("      ")
            };
            first = false;
            lines.push(Line::from(vec![
                head,
                Span::styled(l.to_string(), theme.text()),
            ]));
        }
    }
    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
}

fn status(frame: &mut Frame, app: &App, theme: &Theme, area: Rect) {
    let right = match (&app.message, app.busy) {
        (_, true) => Line::styled("working… ", theme.muted()),
        (Some(m), _) => {
            let style = if m.error {
                theme.error()
            } else {
                theme.accent()
            };
            Line::styled(format!("{} ", m.text), style)
        }
        (None, _) => Line::raw(""),
    };
    let right_w = u16::try_from(right.width())
        .unwrap_or(u16::MAX)
        .min(area.width / 2 + area.width / 4);
    let [l, r] = Layout::horizontal([Constraint::Fill(1), Constraint::Length(right_w)]).areas(area);

    if let Some(strip) = theme.status_strip() {
        frame.buffer_mut().set_style(area, strip);
    }
    let count = |want: fn(&State) -> bool| app.rows.iter().filter(|r| want(&r.state)).count();
    let counts = [
        (count(|s| *s == State::Working), "working", State::Working),
        (count(|s| *s == State::Waiting), "waiting", State::Waiting),
        (count(|s| *s == State::Idle), "idle", State::Idle),
        (count(|s| *s == State::Stopped), "stopped", State::Stopped),
        (
            count(|s| matches!(s, State::Unknown(_))),
            "unknown",
            State::Unknown(String::new()),
        ),
    ];
    let mut left = vec![Span::raw(" ")];
    for (n, word, state) in counts.into_iter().filter(|(n, ..)| *n > 0) {
        if left.len() > 1 {
            left.push(Span::styled(theme.glyphs.separator, theme.muted()));
        }
        let text = if theme.count_marks() {
            format!("{} {n} {word}", theme.state_mark(&state, app.frame))
        } else {
            format!("{n} {word}")
        };
        left.push(Span::styled(text, theme.state(&state)));
    }
    if app.filtering || !app.filter.is_empty() {
        let cursor = if app.filtering { "▏" } else { "" };
        left.push(Span::styled(
            format!("   /{}{cursor}", app.filter),
            theme.accent(),
        ));
    }
    frame.render_widget(Paragraph::new(Line::from(left)), l);
    frame.render_widget(Paragraph::new(right).alignment(Alignment::Right), r);
}

/// The five most used keys and the leader. Fixed, so it never drops out: it fits the narrowest
/// panel (`MIN_WIDTH`).
fn hints(frame: &mut Frame, theme: &Theme, area: Rect) {
    let (style, chip) = theme.footer_key();
    let keys = ENTRIES[..5].iter().map(|e| (e.key, e.word));
    let mut spans = Vec::new();
    // The columns are the same with and without chips: a chip takes over the spaces around
    // its key.
    let mut gap = 1;
    for (key, word) in keys.chain([("␣", "more")]) {
        if chip {
            spans.push(Span::raw(" ".repeat(gap - 1)));
            spans.push(Span::styled(format!(" {key} "), style));
            spans.push(Span::styled(word, theme.muted()));
        } else {
            spans.push(Span::raw(" ".repeat(gap)));
            spans.push(Span::styled(key, style));
            spans.push(Span::styled(format!(" {word}"), theme.muted()));
        }
        // A chip brings its own space before the next word.
        gap = 3;
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

/// Space's menu: every action in columns, greyed where it does not apply to the selected agent.
/// It sits over the bottom of the table, just above the detail pane, which-key style.
fn draw_leader(frame: &mut Frame, app: &App, theme: &Theme, size: Rect) {
    const CELL: usize = 14;
    let width = size.width.saturating_sub(4).min(80);
    let columns = (usize::from(width.saturating_sub(4)) / CELL).max(1);
    let rows = ENTRIES.len().div_ceil(columns);
    let lines: Vec<Line> = (0..rows)
        .map(|row| {
            let spans = (0..columns)
                .filter_map(|col| ENTRIES.get(col * rows + row))
                .flat_map(|e| {
                    let (k, w) = if app.offered(e) {
                        (theme.key(), theme.text())
                    } else {
                        (theme.muted(), theme.muted())
                    };
                    let pad = CELL.saturating_sub(e.word.chars().count() + 3);
                    [
                        Span::styled(e.key, k),
                        Span::raw("  "),
                        Span::styled(format!("{}{}", e.word, " ".repeat(pad)), w),
                    ]
                })
                .collect::<Vec<_>>();
            Line::from(spans)
        })
        .collect();
    let height = u16::try_from(rows).unwrap_or(u16::MAX) + 2;
    let a = areas(size, app.detail_tall);
    let area = Rect {
        x: size.x + (size.width - width) / 2,
        y: a.detail.y.saturating_sub(height),
        width,
        height,
    };
    frame.render_widget(Clear, area);
    let block = Block::bordered()
        .border_type(theme.glyphs.border)
        .border_style(theme.border(true))
        .title(Line::from(Span::styled(" ␣ actions ", theme.key())))
        .title(Line::from(Span::styled(" esc closes ", theme.muted())).right_aligned())
        .style(theme.popup())
        .padding(Padding::horizontal(1));
    frame.render_widget(Paragraph::new(lines).block(block), area);
}

fn draw_popup(frame: &mut Frame, popup: &Popup, app: &App, theme: &Theme, size: Rect) {
    let key = |k: &'static str| Span::styled(k, theme.key());
    let muted = |t: String| Span::styled(t, theme.muted());
    let (title, lines): (String, Vec<Line>) = match popup {
        Popup::Leader => return draw_leader(frame, app, theme, size),
        Popup::Help => (
            " keys ".into(),
            [
                ("↑↓ j k", "move; PgUp PgDn g G jump"),
                ("⏎ a", "attach: this terminal becomes the agent's"),
                (
                    "s",
                    "split: the marked agents, else every running one, side by side",
                ),
                (
                    "t",
                    "tabs: one terminal tab each (Windows Terminal, iTerm2, Terminal.app)",
                ),
                ("n", "new: start the missing ones of the first N of a kind"),
                ("c r x", "clear, restart, stop, after a yes"),
                ("m", "mark; actions then apply to the marked agents"),
                (
                    "L",
                    "label: what the agent is on, shown in place of its first prompt",
                ),
                ("/", "filter by name or what it is on; esc clears"),
                ("l", "a taller detail pane"),
                ("q esc", "quit; agents keep running"),
                ("␣", "every action at a glance; press its key"),
            ]
            .into_iter()
            .map(|(k, what)| {
                Line::from(vec![
                    key(k),
                    Span::raw(" ".repeat(8 - k.chars().count())),
                    muted(what.into()),
                ])
            })
            .chain([
                Line::from(vec![
                    Span::raw("        "),
                    muted(format!("{} comes back to the panel", app.back_keys)),
                ]),
                Line::raw(""),
                Line::from(vec![muted(
                    "* after a state: read from the screen. ! : see the detail pane".into(),
                )]),
            ])
            .collect(),
        ),
        Popup::Confirm { verb, names } => {
            let what = match verb {
                Verb::Clear => format!("{}; each must be idle", app.clear_plan(names)),
                Verb::Restart if names.iter().any(|n| app.named.contains(n)) => {
                    "ends each process and runs its command again, same folder".into()
                }
                Verb::Restart => "ends each process and starts a fresh one, same folder".into(),
                Verb::Stop => "ends each tmux session".into(),
            };
            (
                format!(" {} ", verb.word()),
                vec![
                    Line::styled(
                        format!("{} {}?", verb.word(), names.join(", ")),
                        theme.text(),
                    ),
                    Line::styled(what, theme.muted()),
                    Line::raw(""),
                    Line::from(vec![
                        key("y"),
                        muted(" yes   ".into()),
                        key("n"),
                        muted(" no".into()),
                    ]),
                ],
            )
        }
        Popup::Label { name, text } => (
            format!(" label {name} "),
            vec![
                field_line("text", text, true, theme),
                Line::raw(""),
                Line::from(vec![
                    key("⏎"),
                    muted(" save; empty clears   ".into()),
                    key("esc"),
                    muted(" cancel".into()),
                ]),
            ],
        ),
        Popup::New(form) => {
            let choice = app.kinds.get(form.kind);
            let names = match (choice, form.count.parse::<u32>()) {
                (Some(k), Ok(n)) if (1..=20).contains(&n) => {
                    let list = app.next_new_names(&k.prefix, n);
                    if list.len() <= 4 {
                        format!("will start {}", list.join(", "))
                    } else {
                        format!("will start {}, … ({n} new)", list[..3].join(", "))
                    }
                }
                _ => "how many new agents to start".into(),
            };
            let mut kind_line = vec![Span::styled(
                format!("{:<9}", "kind"),
                if form.field == Field::Kind {
                    theme.key()
                } else {
                    theme.muted()
                },
            )];
            for (i, k) in app.kinds.iter().enumerate() {
                if i == form.kind {
                    kind_line.push(Span::styled(format!("▸ {}   ", k.name), theme.key()));
                } else {
                    kind_line.push(Span::styled(format!("  {}   ", k.name), theme.muted()));
                }
            }
            // An empty field shows what leaving it empty means, until it has the focus.
            let value = |text: &str, field: Field, empty: &str| -> String {
                if text.is_empty() && form.field != field {
                    empty
                } else {
                    text
                }
                .to_string()
            };
            let mut lines = vec![
                Line::from(kind_line),
                field_line("count", &form.count, form.field == Field::Count, theme),
            ];
            lines.push(field_line(
                "folder",
                &value(&form.dir, Field::Dir, "the kind's default"),
                form.field == Field::Dir,
                theme,
            ));
            if form.fields(&app.kinds).contains(&Field::Model) {
                lines.push(field_line(
                    "model",
                    &value(&form.model, Field::Model, "the kind's default"),
                    form.field == Field::Model,
                    theme,
                ));
            }
            (
                " new agents ".into(),
                lines
                    .into_iter()
                    .chain([
                        Line::styled(format!("         {names}"), theme.muted()),
                        Line::raw(""),
                        Line::from(vec![
                            key("⏎"),
                            muted(" start   ".into()),
                            key("tab"),
                            muted(" next   ".into()),
                            key("←→"),
                            muted(" kind   ".into()),
                            key("esc"),
                            muted(" cancel".into()),
                        ]),
                    ])
                    .collect(),
            )
        }
    };
    let width = lines
        .iter()
        .map(Line::width)
        .max()
        .unwrap_or(20)
        .max(title.len());
    // Saturate: the area is clipped to the screen below, and a wrapped size would draw garbage.
    let width = u16::try_from(width).unwrap_or(u16::MAX).saturating_add(4);
    let height = u16::try_from(lines.len())
        .unwrap_or(u16::MAX)
        .saturating_add(2);
    let area = centred(size, width.min(size.width), height.min(size.height));
    frame.render_widget(Clear, area);
    let block = Block::bordered()
        .border_type(theme.glyphs.border)
        .border_style(theme.border(true))
        .title(Line::from(Span::styled(title, theme.key())))
        .style(theme.popup())
        .padding(Padding::horizontal(1));
    frame.render_widget(Paragraph::new(lines).block(block), area);
}

fn field_line<'a>(name: &'static str, value: &str, focused: bool, theme: &Theme) -> Line<'a> {
    let value_style = if focused {
        theme.input()
    } else {
        theme.muted()
    };
    let cursor = if focused { "▏" } else { "" };
    Line::from(vec![
        Span::styled(
            format!("{name:<9}"),
            if focused { theme.key() } else { theme.muted() },
        ),
        Span::styled(format!("{value}{cursor}"), value_style),
    ])
}

fn centred(outer: Rect, width: u16, height: u16) -> Rect {
    Rect {
        x: outer.x + (outer.width - width) / 2,
        y: outer.y + (outer.height - height) / 2,
        width,
        height,
    }
}

/// `12s`, `3m`, `2h`, `4d`. A time in the future, from a clock skew, reads as `0s`.
pub fn ago(now: SystemTime, then: SystemTime) -> String {
    let s = now.duration_since(then).unwrap_or(Duration::ZERO).as_secs();
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m", s / 60),
        3600..86400 => format!("{}h", s / 3600),
        _ => format!("{}d", s / 86400),
    }
}

fn tilde(path: &str) -> String {
    match std::env::var("HOME") {
        Ok(home) if !home.is_empty() && path.starts_with(&home) => {
            format!("~{}", &path[home.len()..])
        }
        _ => path.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ages() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(100_000);
        assert_eq!(ago(now, now - Duration::from_secs(59)), "59s");
        assert_eq!(ago(now, now - Duration::from_secs(61)), "1m");
        assert_eq!(ago(now, now - Duration::from_secs(7200)), "2h");
        assert_eq!(ago(now, now - Duration::from_secs(90_000)), "1d");
        assert_eq!(ago(now, now + Duration::from_secs(5)), "0s");
    }
}
