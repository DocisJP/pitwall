//! The plain-text table `pitwall status` prints.

use crate::display::display_safe;
use crate::kinds::transcript::{cut, first_line};
use crate::state::{AgentState, Source, State};

const DASH: &str = "—";

/// The least "on" and "last" get together before the model column gives up any of its width.
const FLEXIBLE_MIN: usize = 20;

/// One line per agent, fitted to `width` columns. Fixed columns first, then the model takes
/// what it needs as long as "on" and "last" keep [`FLEXIBLE_MIN`], and those two share what is
/// left. An unknown state shows its reason in place of the last message. Every field is made
/// safe to print before it is cut.
pub fn table(rows: &[AgentState], width: usize) -> String {
    let state_w = 16;
    let cost_w = 8;
    let models: Vec<String> = rows
        .iter()
        .map(|r| display_safe(r.model.as_deref().unwrap_or(DASH), false))
        .collect();
    let name_w = rows
        .iter()
        .map(|r| display_safe(&r.name, false).chars().count())
        .max()
        .unwrap_or(4)
        .max(4);
    let kind_w = rows
        .iter()
        .map(|r| display_safe(&r.kind, false).chars().count())
        .max()
        .unwrap_or(4)
        .max(4);
    let fixed = name_w + kind_w + state_w + cost_w + 5;
    let model_w = models
        .iter()
        .map(|m| m.chars().count())
        .max()
        .unwrap_or(0)
        .min(width.saturating_sub(fixed + 1 + FLEXIBLE_MIN))
        .max(5);
    let fixed = fixed + model_w + 1;
    let flexible = width.saturating_sub(fixed).max(FLEXIBLE_MIN);
    let on_w = (flexible * 2 / 5).max(10);
    let last_w = flexible.saturating_sub(on_w + 1).max(10);

    let mut out = format!(
        "{:name_w$} {:kind_w$} {:state_w$} {:model_w$} {:on_w$} {:>cost_w$} {}\n",
        "NAME", "KIND", "STATE", "MODEL", "ON", "COST", "LAST"
    );
    for (r, model) in rows.iter().zip(&models) {
        let state = match (&r.state, r.source) {
            (State::Stopped | State::Unknown(_), _) | (_, Source::Files | Source::Tmux) => {
                r.state.to_string()
            }
            (_, Source::Screen) => format!("{} (screen)", r.state),
        };
        let on =
            r.on.as_deref()
                .and_then(first_line)
                .unwrap_or_else(|| DASH.into());
        let last = match &r.state {
            State::Unknown(why) => why.clone(),
            _ => r
                .last
                .as_deref()
                .and_then(first_line)
                .unwrap_or_else(|| DASH.into()),
        };
        let cost = r.cost.map_or_else(|| DASH.into(), |c| c.to_string());
        out += &format!(
            "{:name_w$} {:kind_w$} {:state_w$} {:model_w$} {:on_w$} {:>cost_w$} {}\n",
            display_safe(&r.name, false),
            display_safe(&r.kind, false),
            display_safe(&state, false),
            pad_cut(model, model_w),
            pad_cut(&display_safe(&on, false), on_w),
            cost,
            cut_to(&display_safe(&last, false), last_w),
        );
    }
    out
}

fn cut_to(text: &str, width: usize) -> String {
    if text.chars().count() <= width {
        text.to_string()
    } else {
        cut(text, width.saturating_sub(1))
    }
}

/// `format!` pads by chars, so a cut string pads right too.
fn pad_cut(text: &str, width: usize) -> String {
    cut_to(text, width)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::Cost;

    fn row(name: &str, state: State) -> AgentState {
        let mut r = AgentState::stopped(name, "claude");
        r.state = state;
        r.source = Source::Files;
        r
    }

    #[test]
    fn renders_states_costs_and_reasons() {
        let mut working = row("E1", State::Working);
        working.on = Some("Brief for E1: plan the widget sweep".into());
        working.last = Some("Reading the worker\nsecond line".into());
        working.cost = Some(Cost {
            usd: 4.1,
            estimate: true,
        });
        let mut screen = row("E2", State::Working);
        screen.source = Source::Screen;
        let unknown = row(
            "E3",
            State::Unknown("session status \"x\" is not busy or idle".into()),
        );
        let stopped = AgentState::stopped("E10", "claude");
        working.model = Some("opus-4-7".into());

        let out = table(&[working, screen, unknown, stopped], 100);
        let expected = "\
NAME KIND   STATE            MODEL    ON                       COST LAST
E1   claude working          opus-4-7 Brief for E1: plan …    ~4.10 Reading the worker
E2   claude working (screen) —        —                           — —
E3   claude ?                —        —                           — session status \"x\" is not busy…
E10  claude stopped          —        —                           — —
";
        assert_eq!(out, expected);
    }

    #[test]
    fn long_text_is_cut_to_the_width() {
        let mut r = row("E1", State::Idle);
        r.last = Some("x".repeat(500));
        for line in table(&[r], 80).lines() {
            assert!(line.chars().count() <= 80, "{line}");
        }
    }

    #[test]
    fn a_long_model_gives_way_on_a_narrow_terminal() {
        let mut r = row("E1", State::Working);
        r.model = Some("gemini-4-neon-high-preview-0612".into());
        r.on = Some("y".repeat(200));
        r.last = Some("x".repeat(200));
        let wide = table(std::slice::from_ref(&r), 200);
        assert!(wide.contains("gemini-4-neon-high-preview-0612 "), "{wide}");
        // 65 is the narrowest that fits: the model is down to its header, "on" and "last" to 10.
        for (width, shown) in [
            (65, " working          gemi… "),
            (80, " gemini-4-neon-high-… "),
        ] {
            let out = table(std::slice::from_ref(&r), width);
            for line in out.lines() {
                assert!(line.chars().count() <= width, "{width}: {line}");
            }
            assert!(out.contains(shown), "{out}");
        }
    }

    #[test]
    fn control_characters_never_reach_the_terminal() {
        let mut r = row("E1\x1b[2J", State::Working);
        r.model = Some("opus\x1b]0;pwned\x07".into());
        r.on = Some("\x1b]0;pwned\x07 brief\rforged".into());
        r.last = Some(format!("{}\x1b]52;c;eA==\x07 \u{9b}2J", "x".repeat(70)));
        let unknown = row("E2", State::Unknown("status \x1b[31mred".into()));
        let out = table(&[r, unknown], 100);
        for bad in ['\x1b', '\x07', '\r', '\u{9b}'] {
            assert!(!out.contains(bad), "{bad:?} in {out:?}");
        }
        assert!(out.contains("E1\u{fffd}[2J"), "{out}");
        assert!(out.contains("red"), "{out}");
    }
}
