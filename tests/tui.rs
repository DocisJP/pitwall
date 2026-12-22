//! The panel without a terminal: keys against `App`, frames against ratatui's `TestBackend`.
//! The clock and the spinner frame are fixed, so the snapshots never drift.

use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use pitwall::kinds::Clear;
use pitwall::palette::{self, Rgb, Selection, ThemeName};
use pitwall::state::{AgentState, Cost, Source, State};
use pitwall::tui::app::{
    Action, App, ENTRIES, Field, KindChoice, Popup, Request, StartArgsEq, Verb,
};
use pitwall::tui::render;
use pitwall::tui::theme::Theme;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::style::Color;

const NOW: u64 = 1_796_400_000;

fn at(secs_before_now: u64) -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(NOW - secs_before_now)
}

fn row(name: &str, kind: &'static str, state: State) -> AgentState {
    let mut s = AgentState::stopped(name, kind);
    s.state = state;
    s
}

fn rows() -> Vec<AgentState> {
    let mut e1 = row("E1", "claude", State::Working);
    e1.source = Source::Files;
    e1.on = Some("pitwall step 5: the TUI".into());
    e1.last = Some("Snapshots pass at 120 and 80 columns.\nNext: the live capture.".into());
    e1.cost = Some(Cost {
        usd: 4.1,
        estimate: true,
    });
    e1.model = Some("opus-5-5".into());
    e1.dir = Some(PathBuf::from("/srv/work/pitwall"));
    e1.changed = Some(at(190));

    let mut e2 = row("E2", "claude", State::Idle);
    e2.source = Source::Screen;
    e2.on = Some("review the upload contract".into());
    e2.last = Some("Done; the gate is green.".into());
    e2.cost = Some(Cost {
        usd: 0.42,
        estimate: true,
    });
    e2.note = Some("state read from the screen: reading sessions/77.json".into());
    e2.changed = Some(at(3 * 3600));

    let e3 = row("E3", "claude", State::Stopped);

    let mut g1 = row("G1", "antigravity", State::Working);
    g1.source = Source::Screen;
    g1.on = Some("draft the release notes".into());
    g1.last = Some("running cargo test".into());
    g1.model = Some("gemini-4-neon-high".into());

    let mut g2 = row(
        "G2",
        "antigravity",
        State::Unknown("reading the screen failed".into()),
    );
    g2.model = Some("gemini-4-carbon-high".into());
    vec![e1, e2, e3, g1, g2]
}

fn kinds() -> Vec<KindChoice> {
    vec![
        KindChoice {
            name: "claude".into(),
            prefix: "E".into(),
            clear: Some(Clear::Types("/clear".into())),
            restart: true,
            model_in_form: false,
        },
        KindChoice {
            name: "antigravity".into(),
            prefix: "G".into(),
            clear: Some(Clear::Types("/clear".into())),
            restart: true,
            model_in_form: true,
        },
    ]
}

fn app() -> App {
    let mut app = App::new(kinds(), at(0));
    app.set_rows(rows(), at(1));
    app.frame = 3;
    app
}

fn draw(app: &mut App, width: u16, height: u16) -> Terminal<TestBackend> {
    draw_in(&Theme::truecolor(), app, width, height)
}

fn draw_in(theme: &Theme, app: &mut App, width: u16, height: u16) -> Terminal<TestBackend> {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal.draw(|f| render::draw(f, app, theme)).unwrap();
    terminal
}

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn press(app: &mut App, keys: &str) -> Option<Action> {
    let mut last = None;
    for c in keys.chars() {
        last = app.handle_key(key(KeyCode::Char(c)));
    }
    last
}

fn rgb(colour: Rgb) -> Color {
    Theme::truecolor().color(colour)
}

/// The cell where `text` first starts on screen.
fn find(terminal: &Terminal<TestBackend>, text: &str) -> (u16, u16) {
    let buf = terminal.backend().buffer();
    for y in 0..buf.area.height {
        let line: String = (0..buf.area.width)
            .map(|x| buf[(x, y)].symbol().to_string())
            .collect();
        if let Some(i) = line.find(text) {
            let x = u16::try_from(line[..i].chars().count()).unwrap();
            return (x, y);
        }
    }
    panic!("{text:?} is not on screen")
}

#[test]
fn wide() {
    insta::assert_snapshot!(draw(&mut app(), 120, 30).backend());
}

#[test]
fn standard() {
    insta::assert_snapshot!(draw(&mut app(), 80, 24).backend());
}

#[test]
fn small() {
    insta::assert_snapshot!(draw(&mut app(), 60, 20).backend());
}

#[test]
fn too_narrow() {
    insta::assert_snapshot!(draw(&mut app(), 50, 20).backend());
}

#[test]
fn empty_and_reading() {
    let mut app = App::new(kinds(), at(0));
    insta::assert_snapshot!("reading", draw(&mut app, 80, 16).backend());
    app.set_rows(Vec::new(), at(0));
    insta::assert_snapshot!("empty", draw(&mut app, 80, 16).backend());
}

#[test]
fn popups() {
    let mut app = app();
    press(&mut app, "r");
    insta::assert_snapshot!("confirm", draw(&mut app, 80, 24).backend());
    app.handle_key(key(KeyCode::Esc));
    press(&mut app, "n3");
    insta::assert_snapshot!("new", draw(&mut app, 80, 24).backend());
    app.handle_key(key(KeyCode::Esc));
    press(&mut app, "?");
    insta::assert_snapshot!("help", draw(&mut app, 100, 30).backend());
}

fn theme(name: ThemeName) -> Theme {
    let selection = Selection::new(name.as_str(), &Default::default()).unwrap();
    Theme::new(selection, true)
}

#[test]
fn every_theme_has_its_panel() {
    for name in ThemeName::ALL {
        let t = draw_in(&theme(name), &mut app(), 120, 30);
        insta::assert_snapshot!(format!("theme_{}", name.as_str()), t.backend());
    }
}

#[test]
fn mono_uses_no_colour() {
    let mut app = app();
    press(&mut app, "m");
    for popup in ["", "?", " ", "n"] {
        app.popup = None;
        press(&mut app, popup);
        let t = draw_in(&theme(ThemeName::Mono), &mut app, 100, 30);
        for cell in &t.backend().buffer().content {
            assert_eq!(
                (cell.fg, cell.bg),
                (Color::Reset, Color::Reset),
                "{popup:?}"
            );
        }
    }
}

#[test]
fn a_painted_theme_fills_the_screen() {
    let t = draw_in(&theme(ThemeName::NeonRain), &mut app(), 120, 30);
    let buf = t.backend().buffer();
    let p = palette::NEON_RAIN;
    assert!(buf.content.iter().all(|c| c.bg != Color::Reset));
    assert_eq!(buf[(0, 0)].fg, rgb(p.border));
    let (x, y) = find(&t, "⠸ working");
    assert_eq!(
        (buf[(x, y)].fg, buf[(x, y)].bg),
        (rgb(p.working), rgb(p.surface))
    );
}

/// A light theme on a dark terminal is only readable if no cell lets the terminal's own
/// background through.
#[test]
fn the_light_theme_paints_every_cell() {
    let mut panel = app();
    press(&mut panel, "m");
    for popup in ["", "?", " ", "n"] {
        panel.popup = None;
        press(&mut panel, popup);
        let t = draw_in(&theme(ThemeName::WhiteNoise), &mut panel, 120, 30);
        let buf = t.backend().buffer();
        assert!(
            buf.content.iter().all(|c| c.bg != Color::Reset),
            "{popup:?}"
        );
    }
    let t = draw_in(&theme(ThemeName::WhiteNoise), &mut app(), 120, 30);
    let p = palette::WHITE_NOISE;
    assert_eq!(t.backend().buffer()[(0, 0)].bg, rgb(p.background));
}

#[test]
fn colours_follow_the_palette() {
    let mut app = app();
    let t = draw(&mut app, 120, 30);
    let buf = t.backend().buffer();
    let cell = |text| {
        let (x, y) = find(&t, text);
        buf[(x, y)].clone()
    };
    assert_eq!(cell("working").fg, rgb(palette::CLASSIC.working));
    assert_eq!(cell("idle*").fg, rgb(palette::CLASSIC.idle));
    assert_eq!(cell("stopped").fg, rgb(palette::CLASSIC.stopped));
    assert_eq!(cell("? unknown").fg, rgb(palette::CLASSIC.unknown));
    // The selected row (E1) sits on the surface colour; the border is the border colour.
    let (x, y) = find(&t, "E1 ");
    assert_eq!(buf[(x, y)].bg, rgb(palette::CLASSIC.surface));
    assert_eq!(buf[(0, 0)].symbol(), "╭");
    assert_eq!(buf[(0, 0)].fg, rgb(palette::CLASSIC.border));
}

#[test]
fn the_selection_follows_its_agent_across_snapshots() {
    let mut app = app();
    press(&mut app, "jj");
    assert_eq!(app.current().unwrap().name, "E3");
    let mut fresh = rows();
    fresh.remove(0);
    app.set_rows(fresh, at(0));
    assert_eq!(app.current().unwrap().name, "E3");
}

#[test]
fn moving_stays_in_bounds() {
    let mut app = app();
    press(&mut app, "k");
    assert_eq!(app.selected, 0);
    press(&mut app, "G");
    assert_eq!(app.current().unwrap().name, "G2");
    press(&mut app, "j");
    assert_eq!(app.current().unwrap().name, "G2");
    press(&mut app, "g");
    assert_eq!(app.selected, 0);
}

#[test]
fn enter_attaches_a_running_agent_only() {
    let mut app = app();
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(Action::Attach("E1".into()))
    );
    press(&mut app, "jj");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert!(app.message.as_ref().unwrap().error);
}

#[test]
fn split_takes_the_marked_or_every_running_agent() {
    let mut app = app();
    // G2's state is unknown, but its session may run, so it is shown; only stopped is left out.
    assert_eq!(
        press(&mut app, "s"),
        Some(Action::Split(vec![
            "E1".into(),
            "E2".into(),
            "G1".into(),
            "G2".into()
        ]))
    );
    press(&mut app, "mjjm");
    assert_eq!(
        press(&mut app, "s"),
        Some(Action::Split(vec!["E1".into(), "G1".into()]))
    );
}

#[test]
fn stopping_asks_first() {
    let mut app = app();
    assert_eq!(press(&mut app, "x"), None);
    assert!(matches!(
        app.popup,
        Some(Popup::Confirm {
            verb: Verb::Stop,
            ..
        })
    ));
    assert_eq!(press(&mut app, "n"), None);
    assert!(app.popup.is_none());
    press(&mut app, "x");
    assert_eq!(
        press(&mut app, "y"),
        Some(Action::Request(Request::Act {
            verb: Verb::Stop,
            names: vec!["E1".into()]
        }))
    );
    assert!(app.busy);
}

#[test]
fn new_skips_running_agents_and_starts_next_free_slots() {
    let mut app = app();
    // In `rows()`, E1 (working) and E2 (idle) run, while E3 is stopped.
    // Asking for 1 new engineer must pick E3 (not already-running E1).
    press(&mut app, "n1");
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(Action::Request(Request::Start {
            names: vec!["E3".into()],
            args: StartArgsEq::default(),
        }))
    );

    // Asking for 1 new antigravity agent when G1 (working) and G2 (unknown) both run must
    // pick G3.
    press(&mut app, "n");
    app.handle_key(key(KeyCode::Up));
    app.handle_key(key(KeyCode::Right));
    app.handle_key(key(KeyCode::Tab));
    press(&mut app, "1");
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(Action::Request(Request::Start {
            names: vec!["G3".into()],
            args: StartArgsEq::default(),
        }))
    );
    // Stopped gap before a running agent: E1 stopped, E2 running -> n1 picks E1, n2 picks E1, E3.
    let mut gapped = App::new(
        vec![KindChoice {
            name: "claude".into(),
            prefix: "E".into(),
            clear: Some(Clear::Types("/clear".into())),
            restart: true,
            model_in_form: false,
        }],
        at(0),
    );
    gapped.set_rows(
        vec![
            row("E1", "claude", State::Stopped),
            row("E2", "claude", State::Working),
        ],
        at(0),
    );
    assert_eq!(gapped.next_new_names("E", 1), ["E1"]);
    assert_eq!(gapped.next_new_names("E", 2), ["E1", "E3"]);

    // Bare `~` expands to $HOME in the folder field.
    if let Ok(home) = std::env::var("HOME")
        && !home.is_empty()
    {
        press(&mut gapped, "n1");
        gapped.handle_key(key(KeyCode::Tab));
        press(&mut gapped, "~");
        assert_eq!(
            gapped.handle_key(key(KeyCode::Enter)),
            Some(Action::Request(Request::Start {
                names: vec!["E1".into()],
                args: StartArgsEq {
                    dir: Some(PathBuf::from(home)),
                    ..StartArgsEq::default()
                },
            }))
        );
    }
}

#[test]
fn new_starts_the_first_n_engineers() {
    let mut app = app();
    press(&mut app, "n3");
    app.handle_key(key(KeyCode::Tab));
    press(&mut app, "/w/e");
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(Action::Request(Request::Start {
            names: vec!["E3".into(), "E4".into(), "E5".into()],
            args: StartArgsEq {
                dir: Some("/w/e".into()),
                ..StartArgsEq::default()
            },
        }))
    );
}

#[test]
fn new_antigravity_agents_may_take_a_model() {
    let mut app = app();
    press(&mut app, "n");
    app.handle_key(key(KeyCode::Right));
    // Right only turns the kind while the kind field has the focus.
    assert!(matches!(&app.popup, Some(Popup::New(f)) if f.kind == 0 && f.field == Field::Count));
    app.handle_key(key(KeyCode::BackTab));
    app.handle_key(key(KeyCode::Right));
    app.handle_key(key(KeyCode::Tab));
    press(&mut app, "2x");
    app.handle_key(key(KeyCode::Tab));
    press(&mut app, "/w/a");
    app.handle_key(key(KeyCode::Tab));
    press(&mut app, "gemini-4-carbon-high");
    // The fields come round again after the model.
    app.handle_key(key(KeyCode::Tab));
    assert!(matches!(&app.popup, Some(Popup::New(f)) if f.field == Field::Kind));
    insta::assert_snapshot!("new_antigravity", draw(&mut app, 80, 24).backend());
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(Action::Request(Request::Start {
            names: vec!["G3".into(), "G4".into()],
            args: StartArgsEq {
                dir: Some("/w/a".into()),
                model: Some("gemini-4-carbon-high".into()),
            },
        }))
    );
}

#[test]
fn new_refuses_a_count_out_of_range() {
    let mut app = app();
    press(&mut app, "n0");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert!(app.popup.is_some(), "the popup stays open to fix the count");
    assert!(app.message.as_ref().unwrap().error);
}

#[test]
fn labels_start_from_what_shows() {
    let mut app = app();
    press(&mut app, "L");
    for _ in 0.."the TUI".len() {
        app.handle_key(key(KeyCode::Backspace));
    }
    press(&mut app, "panel");
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(Action::Request(Request::Label {
            name: "E1".into(),
            text: "pitwall step 5: panel".into()
        }))
    );
}

#[test]
fn the_filter_matches_names_and_what_they_are_on() {
    let mut app = app();
    press(&mut app, "/notes");
    let names: Vec<_> = app.visible().iter().map(|r| r.name.clone()).collect();
    assert_eq!(names, ["G1"]);
    // Keys go to the filter while it is typed: q does not quit.
    assert_eq!(press(&mut app, "q"), None);
    app.handle_key(key(KeyCode::Esc));
    assert_eq!(app.visible().len(), 5);
}

#[test]
fn quit_keys() {
    assert_eq!(press(&mut app(), "q"), Some(Action::Quit));
    assert_eq!(app().handle_key(key(KeyCode::Esc)), Some(Action::Quit));
    let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
    assert_eq!(app().handle_key(ctrl_c), Some(Action::Quit));
}

#[test]
fn control_keys_are_not_their_letter() {
    let mut app = app();
    let ctrl_b = KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL);
    assert_eq!(app.handle_key(ctrl_b), None);
    let alt_x = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::ALT);
    assert_eq!(app.handle_key(alt_x), None);
    assert!(app.popup.is_none());
}

#[test]
fn space_opens_the_leader_and_its_key_runs_the_action() {
    let mut app = app();
    assert_eq!(press(&mut app, " "), None);
    assert_eq!(app.popup, Some(Popup::Leader));
    insta::assert_snapshot!("leader", draw(&mut app, 80, 24).backend());
    // s in the leader is split, as it is outside it.
    assert_eq!(
        press(&mut app, "s"),
        Some(Action::Split(vec![
            "E1".into(),
            "E2".into(),
            "G1".into(),
            "G2".into()
        ]))
    );
    assert!(app.popup.is_none());
    // A second space, or esc, closes it and does nothing.
    press(&mut app, "  ");
    assert!(app.popup.is_none());
    press(&mut app, " ");
    assert_eq!(app.handle_key(key(KeyCode::Esc)), None);
    assert!(app.popup.is_none());
}

#[test]
fn the_leader_greys_what_the_agent_lacks() {
    let mut app = app();
    let word = |w: &str| *ENTRIES.iter().find(|e| e.word == w).unwrap();
    assert!(app.offered(&word("attach")));
    press(&mut app, "jj");
    assert_eq!(app.current().unwrap().name, "E3");
    assert!(!app.offered(&word("attach")), "E3 is stopped");
}

#[test]
fn m_marks_and_space_does_not() {
    let mut app = app();
    press(&mut app, "m");
    assert!(app.marked.contains("E1"));
    assert_eq!(app.current().unwrap().name, "E2", "marking moves down");
    press(&mut app, " ");
    assert_eq!(app.marked.len(), 1);
}

#[test]
fn the_footer_holds_at_the_narrowest_width() {
    let mut app = app();
    let t = draw(&mut app, render::MIN_WIDTH, 20);
    let buf = t.backend().buffer();
    let last: String = (0..buf.area.width)
        .map(|x| buf[(x, buf.area.height - 1)].symbol().to_string())
        .collect();
    assert_eq!(
        last.trim_end(),
        " ⏎ attach   s split   n new   c clear   q quit   ␣ more"
    );
}

#[test]
fn the_detail_pane_says_how_to_come_back() {
    let mut app = app();
    app.back_keys = "Ctrl-A L or F12".into();
    let t = draw(&mut app, 100, 30);
    find(&t, "⏎ attach · Ctrl-A L or F12 returns");
    // Not for a stopped agent, which cannot be attached.
    press(&mut app, "jj");
    let t = draw(&mut app, 100, 30);
    let buf = t.backend().buffer();
    let all: String = (0..buf.area.height)
        .flat_map(|y| (0..buf.area.width).map(move |x| (x, y)))
        .map(|p| buf[p].symbol().to_string())
        .collect();
    assert!(!all.contains("returns"));
}

#[test]
fn an_outdated_panel_says_so_in_its_header() {
    let mut app = app();
    app.outdated = true;
    let t = draw(&mut app, 80, 24);
    let (x, y) = find(&t, "pitwall was updated: restart with q then pitwall");
    assert_eq!(y, 0, "it sits in the header");
    assert_eq!(
        t.backend().buffer()[(x, y)].fg,
        rgb(palette::CLASSIC.unknown)
    );
}

#[test]
fn the_header_names_the_workspace_in_the_title_style() {
    let mut app = app();
    let t = draw(&mut app, 80, 24);
    let buf = t.backend().buffer();
    let header: String = (0..buf.area.width)
        .map(|x| buf[(x, 0)].symbol().to_string())
        .collect();
    assert!(!header.contains("acme"), "no workspace, no name: {header}");
    app.workspace = "acme".into();
    let t = draw(&mut app, 80, 24);
    let (x, y) = find(&t, "acme");
    assert_eq!(y, 0, "it sits in the header");
    let (px, py) = find(&t, "pitwall");
    assert_eq!(py, 0);
    assert!(px < x, "after the panel's name");
    let (name, ws) = (
        &t.backend().buffer()[(px, py)],
        &t.backend().buffer()[(x, y)],
    );
    assert_eq!((ws.fg, ws.modifier), (name.fg, name.modifier));
}

#[test]
fn a_rewritten_binary_is_outdated() {
    use pitwall::tui::{outdated, stamp};
    let dir = tempfile::tempdir().unwrap();
    let pitwall = dir.path().join("pitwall");
    std::fs::write(&pitwall, b"one build").unwrap();
    let started_as = stamp(&pitwall);
    assert!(!outdated(&pitwall, started_as));
    std::fs::write(&pitwall, b"a longer, newer build").unwrap();
    assert!(outdated(&pitwall, started_as));
    std::fs::remove_file(&pitwall).unwrap();
    assert!(outdated(&pitwall, started_as), "gone counts as changed");
    assert!(!outdated(&pitwall, None), "never read, never flagged");
}

#[test]
fn a_click_selects_and_a_double_click_attaches() {
    let mut app = app();
    let t = draw(&mut app, 120, 30);
    let a = render::areas(t.backend().buffer().area, false);
    let click = |row| MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 5,
        row,
        modifiers: KeyModifiers::NONE,
    };
    let now = std::time::Instant::now();
    let first = a.first_row();
    assert_eq!(
        app.handle_mouse(click(first + 1), first, a.row_count(), now),
        None
    );
    assert_eq!(app.current().unwrap().name, "E2");
    let soon = now + Duration::from_millis(200);
    assert_eq!(
        app.handle_mouse(click(first + 1), first, a.row_count(), soon),
        Some(Action::Attach("E2".into()))
    );
    // Below the last agent nothing happens.
    assert_eq!(
        app.handle_mouse(click(first + 20), first, a.row_count(), soon),
        None
    );
    assert_eq!(app.current().unwrap().name, "E2");
}

/// The poll thread's half: `perform` against a private tmux server, with `sleep` for claude.
mod perform {
    use pitwall::config::Config;
    use pitwall::kinds::Ctx;
    use pitwall::labels::Labels;
    use pitwall::tmux::Tmux;
    use pitwall::tui::app::{Request, StartArgsEq, Verb};
    use pitwall::tui::perform;

    struct Server {
        ctx: Ctx,
        root: tempfile::TempDir,
    }

    impl Drop for Server {
        #[expect(
            clippy::let_underscore_must_use,
            reason = "best-effort cleanup: the server may already be gone"
        )]
        fn drop(&mut self) {
            let _ = self.ctx.tmux.run(&["kill-server"]);
        }
    }

    fn server() -> Option<Server> {
        if std::process::Command::new("tmux")
            .arg("-V")
            .output()
            .is_err()
        {
            eprintln!("skipped: tmux is not installed");
            return None;
        }
        let root = tempfile::tempdir().unwrap();
        let mut config = Config::builtin(root.path(), Some(root.path().join("claude")));
        config.tmux.socket = Some(root.path().join("sock").to_string_lossy().into_owned());
        let claude = config.kind.claude.as_mut().unwrap();
        claude.dir = root.path().to_path_buf();
        claude.command = "sleep 600".into();
        let tmux = Tmux::new(config.tmux.socket_override().unwrap_or_default()).unwrap();
        Some(Server {
            ctx: Ctx::new(config, tmux, Labels::default()),
            root,
        })
    }

    #[test]
    fn start_stop_and_label() {
        let Some(s) = server() else { return };
        let labels = s.root.path().join("labels.json");
        let names = vec!["E1".to_string(), "E2".to_string()];
        let start = Request::Start {
            names: names.clone(),
            args: StartArgsEq::default(),
        };
        assert_eq!(
            perform(&s.ctx, &labels, &start),
            Ok("E1 started, E2 started".into())
        );
        assert_eq!(
            perform(&s.ctx, &labels, &start),
            Ok("E1 already runs, E2 already runs".into())
        );

        let stop = Request::Act {
            verb: Verb::Stop,
            names: vec!["E2".into()],
        };
        assert_eq!(perform(&s.ctx, &labels, &stop), Ok("E2 stopped".into()));
        assert!(!s.ctx.tmux.has_session("E2").unwrap());
        assert!(s.ctx.tmux.has_session("E1").unwrap());
        let again = perform(&s.ctx, &labels, &stop).unwrap_err();
        assert!(again.contains("E2: E2 is not running"), "{again}");

        let label = Request::Label {
            name: "E1".into(),
            text: "the panel".into(),
        };
        assert_eq!(perform(&s.ctx, &labels, &label), Ok("E1: labelled".into()));
        assert_eq!(Labels::load(&labels).unwrap().get("E1"), Some("the panel"));
    }
}

/// The panel with two generic tables, one with a clear and a model, one with neither.
fn generic_app() -> App {
    let mut choices = kinds();
    let table = |name: &str, prefix: &str, clear: Option<Clear>, model_in_form| KindChoice {
        name: name.into(),
        prefix: prefix.into(),
        clear,
        restart: true,
        model_in_form,
    };
    let reset = Clear::Types("/reset".into());
    choices.push(table("generic.aider", "A", Some(reset), true));
    choices.push(table("generic.repl", "R", None, false));
    choices.push(table("fresh", "F", Some(Clear::NewSession), false));
    let mut app = App::new(choices, at(0));
    app.set_rows(
        vec![
            row("E1", "claude", State::Idle),
            row("A1", "generic.aider", State::Idle),
            row("A2", "generic.aider", State::Idle),
            row("R1", "generic.repl", State::Idle),
            row("F1", "fresh", State::Idle),
        ],
        at(1),
    );
    app
}

#[test]
fn the_clear_confirmation_says_what_each_kind_does() {
    let cases = [
        ("c", "types /clear; each must be idle"),
        ("jc", "types /reset; each must be idle"),
        ("mmmc", "types /clear or types /reset; each must be idle"),
        ("jjjjc", "restarts on a new session; each must be idle"),
    ];
    for (keys, want) in cases {
        let mut app = generic_app();
        press(&mut app, keys);
        let screen = draw(&mut app, 100, 24).backend().to_string();
        assert!(screen.contains(want), "{keys}: {screen}");
    }
}

#[test]
fn a_table_without_a_clear_does_not_offer_it() {
    let clear = ENTRIES.iter().find(|e| e.word == "clear").unwrap();
    let mut app = generic_app();
    press(&mut app, "j");
    assert!(app.offered(clear), "generic.aider has one");
    press(&mut app, "jj");
    assert!(!app.offered(clear), "generic.repl has none");
    press(&mut app, "c");
    assert!(app.popup.is_none());
    let message = app.message.unwrap().text;
    assert_eq!(message, "clear is not offered for generic.repl agents");
}

#[test]
fn a_named_agent_shows_first_and_offers_no_clear() {
    let mut app = App::new(kinds(), at(0));
    app.named.insert("Manager".into());
    let mut manager = row("Manager", "claude", State::Working);
    manager.source = Source::Files;
    manager.on = Some("coordinate the release".into());
    app.set_rows([vec![manager], rows()].concat(), at(1));
    app.frame = 3;
    press(&mut app, " ");
    insta::assert_snapshot!("named", draw(&mut app, 100, 24).backend());
    press(&mut app, "c");
    assert_eq!(app.popup, None);
    let message = app.message.take().unwrap().text;
    assert_eq!(message, "clear is not offered for Manager");
    press(&mut app, "r");
    assert_eq!(
        app.popup,
        Some(Popup::Confirm {
            verb: Verb::Restart,
            names: vec!["Manager".into()]
        })
    );
}

#[test]
fn the_form_asks_for_a_model_by_table() {
    let mut app = generic_app();
    press(&mut app, "n");
    for (kind, asks) in [(2, true), (3, false)] {
        let Some(Popup::New(form)) = &mut app.popup else {
            panic!("no form")
        };
        form.kind = kind;
        assert_eq!(
            form.fields(&app.kinds).contains(&Field::Model),
            asks,
            "{kind}"
        );
    }
}
