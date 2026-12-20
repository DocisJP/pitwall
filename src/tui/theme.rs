//! Turns a theme into terminal colours, styles and glyphs. Truecolour where the terminal says it
//! has it (`COLORTERM`), else the nearest of the 256 colours, so Terminal.app and older
//! terminals get the same look as close as they can show. A theme changes glyphs and styles,
//! never where anything is.

use anyhow::Result;
use ratatui::style::{Color, Modifier, Style};
use ratatui::widgets::BorderType;

use crate::config::ThemeConfig;
use crate::palette::{self, Palette, Rgb, Selection, ThemeName};
use crate::state::State;

const DOTS: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// What a theme writes. Every mark is one cell wide.
#[derive(Debug, Clone, Copy)]
pub struct Glyphs {
    pub border: BorderType,
    pub selection: &'static str,
    /// The frames of the working spinner.
    pub working: &'static [&'static str],
    pub waiting: &'static str,
    pub idle: &'static str,
    pub stopped: &'static str,
    pub unknown: &'static str,
    /// The panel's name in its header, and what follows it.
    pub name: &'static str,
    pub subtitle: &'static str,
    /// Around the panel's name.
    pub title: (&'static str, &'static str),
    /// Around the time of the last read.
    pub read: (&'static str, &'static str),
    /// Around the detail pane's title and its attach hint.
    pub pane: (&'static str, &'static str),
    /// Between the parts of the detail title and the state counts.
    pub separator: &'static str,
    /// Draw one border cell before and after a framed title.
    pub mounted: bool,
}

/// How keys are set apart from the words around them.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Keys {
    Plain,
    Chip,
    Underlined,
}

/// The styles a theme adds on top of its colours.
#[derive(Debug, Clone, Copy)]
struct Chrome {
    keys: Keys,
    /// The column header: in the accent colour, or underlined.
    header_accent: bool,
    header_underlined: bool,
    /// The status line sits on a surface strip.
    status_strip: bool,
    /// The state counts carry their state mark.
    count_marks: bool,
    /// The detail pane's border is the accent colour.
    accent_pane: bool,
}

const CLASSIC: (Glyphs, Chrome) = (
    Glyphs {
        border: BorderType::Rounded,
        selection: "▌",
        working: DOTS,
        waiting: "◆",
        idle: "●",
        stopped: "○",
        unknown: "?",
        name: crate::app::APP,
        subtitle: "",
        title: (" ", " "),
        read: (" ", " "),
        pane: (" ", " "),
        separator: " · ",
        mounted: false,
    },
    Chrome {
        keys: Keys::Plain,
        header_accent: false,
        header_underlined: false,
        status_strip: false,
        count_marks: false,
        accent_pane: true,
    },
);

const NEON_RAIN: (Glyphs, Chrome) = (
    Glyphs {
        border: BorderType::Thick,
        selection: "▊",
        working: DOTS,
        waiting: "◆",
        idle: "◇",
        stopped: "✕",
        unknown: "?",
        name: "PITWALL",
        subtitle: " // LANES",
        title: (" ◢ ", " ◣ "),
        read: (" ◈ ", " "),
        pane: (" ▸ ", " "),
        separator: " · ",
        mounted: true,
    },
    Chrome {
        keys: Keys::Chip,
        header_accent: false,
        header_underlined: false,
        status_strip: false,
        count_marks: true,
        accent_pane: false,
    },
);

const SODIUM: (Glyphs, Chrome) = (
    Glyphs {
        border: BorderType::Double,
        selection: "▶",
        working: &["⠷", "⠯", "⠟", "⠻", "⠽", "⠾"],
        waiting: "◈",
        idle: "▪",
        stopped: "□",
        unknown: "?",
        name: "PITWALL",
        subtitle: " :: TELEMETRY",
        title: (" [ ", " ] "),
        read: (" [ ", " ] "),
        pane: (" [ ", " ] "),
        separator: " :: ",
        mounted: true,
    },
    Chrome {
        keys: Keys::Underlined,
        header_accent: true,
        header_underlined: false,
        status_strip: true,
        count_marks: true,
        accent_pane: false,
    },
);

const BLACK_ICE: (Glyphs, Chrome) = (
    Glyphs {
        border: BorderType::Plain,
        selection: "▌",
        working: &["⠯", "⠟", "⠻", "⠽", "⠾", "⠷"],
        waiting: "◈",
        idle: "◦",
        stopped: "×",
        unknown: "?",
        name: crate::app::APP,
        subtitle: " // net.lanes",
        title: ("┤ ", " ├"),
        read: ("┤ ", " ├"),
        pane: ("┤ ", " ├"),
        separator: " · ",
        mounted: true,
    },
    Chrome {
        keys: Keys::Chip,
        header_accent: false,
        header_underlined: true,
        status_strip: false,
        count_marks: true,
        accent_pane: false,
    },
);

const WHITE_NOISE: (Glyphs, Chrome) = (
    Glyphs {
        border: BorderType::Plain,
        selection: "▐",
        working: &["⣾", "⣽", "⣻", "⢿", "⡿", "⣟", "⣯", "⣷"],
        waiting: "▲",
        idle: "△",
        stopped: "✕",
        unknown: "?",
        name: "PITWALL",
        subtitle: " ░ LANES",
        title: (" ▚ ", " ▞ "),
        read: (" ░ ", " "),
        pane: (" ▸ ", " "),
        separator: " · ",
        mounted: true,
    },
    Chrome {
        keys: Keys::Chip,
        header_accent: true,
        header_underlined: false,
        status_strip: true,
        count_marks: true,
        accent_pane: true,
    },
);

#[derive(Debug, Clone, Copy)]
pub struct Theme {
    palette: Option<Palette>,
    pub glyphs: Glyphs,
    chrome: Chrome,
    /// Whether the screen is filled with the background colour.
    paints: bool,
    truecolor: bool,
}

impl Theme {
    pub fn new(selection: Selection, truecolor: bool) -> Self {
        let (glyphs, chrome) = match selection.name {
            ThemeName::NeonRain => NEON_RAIN,
            ThemeName::Sodium => SODIUM,
            ThemeName::BlackIce => BLACK_ICE,
            ThemeName::WhiteNoise => WHITE_NOISE,
            ThemeName::Classic | ThemeName::Mono => CLASSIC,
        };
        // `classic` leaves the terminal's background unless the config names another.
        let paints = selection.palette.is_some_and(|p| {
            selection.name != ThemeName::Classic || p.background != palette::CLASSIC.background
        });
        Self {
            paints,
            palette: selection.palette,
            glyphs,
            chrome,
            truecolor,
        }
    }

    /// The configured theme (`mono` under `NO_COLOR`), as far as this terminal can show it.
    pub fn detect(config: &ThemeConfig) -> Result<Self> {
        let colorterm = std::env::var("COLORTERM").unwrap_or_default();
        Ok(Self::new(
            config.selection(palette::no_color())?,
            matches!(colorterm.as_str(), "truecolor" | "24bit"),
        ))
    }

    /// `classic`, fixed for tests, so they do not depend on the terminal running them.
    pub fn truecolor() -> Self {
        let selection = Selection {
            name: ThemeName::Classic,
            palette: Some(palette::CLASSIC),
        };
        Self::new(selection, true)
    }

    pub fn color(&self, rgb: Rgb) -> Color {
        let Rgb(r, g, b) = rgb;
        if self.truecolor {
            Color::Rgb(r, g, b)
        } else {
            Color::Indexed(nearest_256(r, g, b))
        }
    }

    /// The colour of a slot as foreground, or `mono` without one.
    fn fg(&self, slot: fn(&Palette) -> Rgb, mono: Modifier) -> Style {
        match &self.palette {
            Some(p) => Style::new().fg(self.color(slot(p))),
            None => Style::new().add_modifier(mono),
        }
    }

    fn bg(&self, slot: fn(&Palette) -> Rgb) -> Style {
        match &self.palette {
            Some(p) => Style::new().bg(self.color(slot(p))),
            None => Style::new(),
        }
    }

    /// The screen under everything, for a theme that paints its own.
    pub fn base(&self) -> Option<Style> {
        let background = self.palette.filter(|_| self.paints)?.background;
        Some(self.text().bg(self.color(background)))
    }

    pub fn popup(&self) -> Style {
        self.text().patch(self.bg(|p| p.surface))
    }

    pub fn text(&self) -> Style {
        self.fg(|p| p.text, Modifier::empty())
    }

    pub fn muted(&self) -> Style {
        self.fg(|p| p.muted, Modifier::DIM)
    }

    pub fn accent(&self) -> Style {
        self.fg(|p| p.accent, Modifier::BOLD)
    }

    pub fn warning(&self) -> Style {
        self.fg(|p| p.unknown, Modifier::BOLD)
    }

    pub fn error(&self) -> Style {
        self.fg(|p| p.stopped, Modifier::REVERSED)
            .add_modifier(Modifier::BOLD)
    }

    pub fn state(&self, state: &State) -> Style {
        match state {
            State::Working => self.fg(|p| p.working, Modifier::BOLD),
            State::Waiting => self.fg(|p| p.waiting, Modifier::REVERSED),
            State::Idle => self.fg(|p| p.idle, Modifier::empty()),
            State::Stopped => self.fg(|p| p.stopped, Modifier::DIM),
            State::Unknown(_) => self.warning(),
        }
    }

    pub fn state_mark(&self, state: &State, frame: usize) -> &'static str {
        let g = &self.glyphs;
        match state {
            State::Working => g.working[frame % g.working.len()],
            State::Waiting => g.waiting,
            State::Idle => g.idle,
            State::Stopped => g.stopped,
            State::Unknown(_) => g.unknown,
        }
    }

    pub fn count_marks(&self) -> bool {
        self.chrome.count_marks
    }

    pub fn border(&self, focused: bool) -> Style {
        if focused {
            self.fg(|p| p.accent, Modifier::empty())
        } else {
            self.fg(|p| p.border, Modifier::DIM)
        }
    }

    pub fn pane_border(&self) -> Style {
        self.border(self.chrome.accent_pane)
    }

    /// The brackets around a title.
    pub fn bracket(&self) -> Style {
        match self.glyphs.border {
            BorderType::Thick => self.key(),
            _ => self.border(false),
        }
    }

    pub fn header(&self) -> Style {
        let style = if self.chrome.header_accent {
            self.accent()
        } else {
            self.muted()
        };
        let style = style.add_modifier(Modifier::BOLD);
        if self.chrome.header_underlined {
            style.add_modifier(Modifier::UNDERLINED)
        } else {
            style
        }
    }

    pub fn status_strip(&self) -> Option<Style> {
        self.chrome.status_strip.then(|| self.bg(|p| p.surface))
    }

    pub fn selected(&self) -> Style {
        let mono = if self.palette.is_none() {
            Modifier::REVERSED
        } else {
            Modifier::empty()
        };
        self.bg(|p| p.surface).add_modifier(Modifier::BOLD | mono)
    }

    /// The field being typed into.
    pub fn input(&self) -> Style {
        let mark = if self.palette.is_none() {
            Modifier::REVERSED
        } else {
            Modifier::UNDERLINED
        };
        self.text().add_modifier(mark)
    }

    pub fn key(&self) -> Style {
        self.accent().add_modifier(Modifier::BOLD)
    }

    /// A key in the footer. A chip also covers the space on each side of the key.
    pub fn footer_key(&self) -> (Style, bool) {
        match self.chrome.keys {
            Keys::Plain => (self.key(), false),
            Keys::Chip => (self.key().patch(self.bg(|p| p.surface)), true),
            Keys::Underlined => (self.key().add_modifier(Modifier::UNDERLINED), false),
        }
    }
}

/// The closer of the 6×6×6 cube colour and the grey ramp colour, by squared distance.
pub fn nearest_256(r: u8, g: u8, b: u8) -> u8 {
    const LEVELS: [u8; 6] = [0, 95, 135, 175, 215, 255];
    let level = |v: u8| {
        (0u8..)
            .zip(LEVELS)
            .min_by_key(|(_, l)| (i32::from(*l) - i32::from(v)).abs())
            .map_or(0, |(i, _)| i)
    };
    let (ri, gi, bi) = (level(r), level(g), level(b));
    let cube = (
        LEVELS[usize::from(ri)],
        LEVELS[usize::from(gi)],
        LEVELS[usize::from(bi)],
    );
    let avg = (u32::from(r) + u32::from(g) + u32::from(b)) / 3;
    // The ramp is 8, 18, … 238: round to the nearest step, not down.
    let gi_ramp = ((avg + 5).saturating_sub(8) / 10).min(23) as u8;
    let grey = 8 + 10 * gi_ramp;
    let dist = |(a, b2, c): (u8, u8, u8)| {
        let d = |x: u8, y: u8| (i32::from(x) - i32::from(y)).pow(2);
        d(a, r) + d(b2, g) + d(c, b)
    };
    if dist((grey, grey, grey)) < dist(cube) {
        232 + gi_ramp
    } else {
        16 + 36 * ri + 6 * gi + bi
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nearest_colours() {
        assert_eq!(nearest_256(0, 0, 0), 16);
        assert_eq!(nearest_256(255, 255, 255), 231);
        assert_eq!(nearest_256(255, 0, 0), 196);
        // A dark grey goes to the grey ramp, not the cube.
        assert_eq!(nearest_256(0x30, 0x36, 0x3d), 237);
    }

    #[test]
    fn truecolour_keeps_rgb() {
        let green = Rgb(0x7e, 0xe7, 0x87);
        assert_eq!(
            Theme::truecolor().color(green),
            Color::Rgb(0x7e, 0xe7, 0x87)
        );
        let narrow = Theme {
            truecolor: false,
            ..Theme::truecolor()
        };
        assert!(matches!(narrow.color(green), Color::Indexed(_)));
    }

    #[test]
    fn only_a_painting_theme_or_an_override_fills_the_background() {
        assert!(Theme::truecolor().base().is_none());
        let selection = Selection {
            name: ThemeName::Classic,
            palette: Some(Palette {
                background: Rgb(0, 0, 0),
                ..palette::CLASSIC
            }),
        };
        assert!(Theme::new(selection, true).base().is_some());
        assert!(Theme::new(Selection::MONO, true).base().is_none());
    }
}
