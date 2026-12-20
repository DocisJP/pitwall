//! The colours of everything `pitwall` draws, in one place: the panel and the tmux pane titles.
//! A theme is a name and, unless it is `mono`, one RGB value per slot.

use std::collections::BTreeMap;
use std::fmt;

use anyhow::{Context, Result, bail};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rgb(pub u8, pub u8, pub u8);

impl Rgb {
    const fn hex(v: u32) -> Self {
        let [_, r, g, b] = v.to_be_bytes();
        Self(r, g, b)
    }

    /// Strictly `#rrggbb`.
    pub fn parse(text: &str) -> Option<Self> {
        let digits = text.strip_prefix('#')?;
        // `from_str_radix` alone would take a sign.
        if digits.len() != 6 || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        u32::from_str_radix(digits, 16).ok().map(Self::hex)
    }
}

impl fmt::Display for Rgb {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "#{:02x}{:02x}{:02x}", self.0, self.1, self.2)
    }
}

macro_rules! palette {
    ($($slot:ident),+) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub struct Palette {
            $(pub $slot: Rgb,)+
        }

        /// The slot names `[theme.colors]` accepts.
        pub const SLOTS: &[&str] = &[$(stringify!($slot)),+];

        impl Palette {
            pub fn slot_mut(&mut self, name: &str) -> Option<&mut Rgb> {
                match name {
                    $(stringify!($slot) => Some(&mut self.$slot),)+
                    _ => None,
                }
            }
        }
    };
}

palette!(
    working, waiting, idle, stopped, unknown, accent, border, text, muted, surface, background
);

pub const NEON_RAIN: Palette = Palette {
    working: Rgb::hex(0x00f0ff),
    waiting: Rgb::hex(0xd884ff),
    idle: Rgb::hex(0xa69ad9),
    stopped: Rgb::hex(0xff4d6d),
    unknown: Rgb::hex(0xffc23d),
    accent: Rgb::hex(0xff4dc4),
    border: Rgb::hex(0x543d96),
    text: Rgb::hex(0xf2eeff),
    muted: Rgb::hex(0x9185c4),
    surface: Rgb::hex(0x221847),
    background: Rgb::hex(0x090714),
};

pub const SODIUM: Palette = Palette {
    working: Rgb::hex(0xc4f542),
    waiting: Rgb::hex(0x5ce1e6),
    idle: Rgb::hex(0xbaa38d),
    stopped: Rgb::hex(0xff5c47),
    unknown: Rgb::hex(0xffd43b),
    accent: Rgb::hex(0xff9a2e),
    border: Rgb::hex(0x754e2c),
    text: Rgb::hex(0xfaefe0),
    muted: Rgb::hex(0xa38c76),
    surface: Rgb::hex(0x2e1f14),
    background: Rgb::hex(0x110b07),
};

pub const BLACK_ICE: Palette = Palette {
    working: Rgb::hex(0x52ffd1),
    waiting: Rgb::hex(0xb899ff),
    idle: Rgb::hex(0x82ba9f),
    stopped: Rgb::hex(0xff5e73),
    unknown: Rgb::hex(0xebcf3b),
    accent: Rgb::hex(0x00ff88),
    border: Rgb::hex(0x216646),
    text: Rgb::hex(0xdffff0),
    muted: Rgb::hex(0x6ea88e),
    surface: Rgb::hex(0x0d2b1d),
    background: Rgb::hex(0x030d08),
};

/// The light one: ink on bleached lavender. It paints its own background, so it reads the same on
/// a dark terminal.
pub const WHITE_NOISE: Palette = Palette {
    working: Rgb::hex(0x00647e),
    waiting: Rgb::hex(0x7b2fd6),
    idle: Rgb::hex(0x625c87),
    stopped: Rgb::hex(0xb80d2a),
    unknown: Rgb::hex(0x7f5300),
    accent: Rgb::hex(0xb5006e),
    border: Rgb::hex(0x8f82c4),
    text: Rgb::hex(0x160f2e),
    muted: Rgb::hex(0x5e557f),
    surface: Rgb::hex(0xe4def4),
    background: Rgb::hex(0xf5f3fb),
};

/// `background` is not painted by this theme (the terminal's own shows through); it is the
/// dark the other colours were chosen against.
pub const CLASSIC: Palette = Palette {
    working: Rgb::hex(0x7ee787),
    waiting: Rgb::hex(0xd2a8ff),
    idle: Rgb::hex(0x8b949e),
    stopped: Rgb::hex(0xf85149),
    unknown: Rgb::hex(0xd29922),
    accent: Rgb::hex(0x58a6ff),
    border: Rgb::hex(0x30363d),
    text: Rgb::hex(0xe6edf3),
    muted: Rgb::hex(0x7d8590),
    surface: Rgb::hex(0x21262d),
    background: Rgb::hex(0x0d1117),
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThemeName {
    NeonRain,
    Sodium,
    BlackIce,
    WhiteNoise,
    Classic,
    Mono,
}

impl ThemeName {
    pub const ALL: [Self; 6] = [
        Self::NeonRain,
        Self::Sodium,
        Self::BlackIce,
        Self::WhiteNoise,
        Self::Classic,
        Self::Mono,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NeonRain => "neon-rain",
            Self::Sodium => "sodium",
            Self::BlackIce => "black-ice",
            Self::WhiteNoise => "white-noise",
            Self::Classic => "classic",
            Self::Mono => "mono",
        }
    }

    pub const fn palette(self) -> Option<Palette> {
        match self {
            Self::NeonRain => Some(NEON_RAIN),
            Self::Sodium => Some(SODIUM),
            Self::BlackIce => Some(BLACK_ICE),
            Self::WhiteNoise => Some(WHITE_NOISE),
            Self::Classic => Some(CLASSIC),
            Self::Mono => None,
        }
    }
}

/// The theme in effect: its name picks the glyphs, `palette` is `None` when nothing is coloured.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Selection {
    pub name: ThemeName,
    pub palette: Option<Palette>,
}

impl Selection {
    pub const MONO: Self = Self {
        name: ThemeName::Mono,
        palette: None,
    };

    /// The built-in theme `name` with `overrides` (slot name to `#rrggbb`) on top.
    pub fn new(name: &str, overrides: &BTreeMap<String, String>) -> Result<Self> {
        let name = ThemeName::ALL
            .into_iter()
            .find(|t| t.as_str() == name)
            .with_context(|| {
                let valid = ThemeName::ALL.map(ThemeName::as_str).join(", ");
                format!("unknown theme {name:?}; the themes are {valid}")
            })?;
        let mut palette = name.palette();
        if palette.is_none() && !overrides.is_empty() {
            bail!("theme mono has no colours: remove [theme.colors] or pick another theme");
        }
        if let Some(p) = &mut palette {
            for (slot, hex) in overrides {
                let target = p.slot_mut(slot).with_context(|| {
                    let valid = SLOTS.join(", ");
                    format!("unknown colour slot {slot:?}; the slots are {valid}")
                })?;
                *target = Rgb::parse(hex).with_context(|| {
                    format!("theme.colors.{slot}: bad colour {hex:?}; write it as \"#rrggbb\"")
                })?;
            }
        }
        Ok(Self { name, palette })
    }

    /// The colour of a slot as tmux writes it; `default` when nothing is coloured.
    pub fn tmux(&self, slot: fn(&Palette) -> Rgb) -> String {
        self.palette
            .as_ref()
            .map_or_else(|| "default".to_string(), |p| slot(p).to_string())
    }
}

/// <https://no-color.org>: any non-empty value.
pub fn no_color() -> bool {
    std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// WCAG 2.1 relative luminance.
    fn luminance(Rgb(r, g, b): Rgb) -> f64 {
        let linear = |c: u8| {
            let c = f64::from(c) / 255.0;
            if c <= 0.04045 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * linear(r) + 0.7152 * linear(g) + 0.0722 * linear(b)
    }

    fn contrast(a: Rgb, b: Rgb) -> f64 {
        let (a, b) = (luminance(a), luminance(b));
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }

    #[test]
    fn text_slots_of_every_theme_are_readable() {
        for theme in ThemeName::ALL {
            let Some(p) = theme.palette() else { continue };
            for (slot, colour) in [
                ("working", p.working),
                ("waiting", p.waiting),
                ("idle", p.idle),
                ("stopped", p.stopped),
                ("unknown", p.unknown),
                ("accent", p.accent),
                ("text", p.text),
                ("muted", p.muted),
            ] {
                let ratio = contrast(colour, p.background);
                assert!(ratio >= 4.5, "{} {slot}: {ratio:.2}", theme.as_str());
            }
        }
    }

    fn overrides(slot: &str, hex: &str) -> BTreeMap<String, String> {
        BTreeMap::from([(slot.to_string(), hex.to_string())])
    }

    #[test]
    fn an_override_replaces_one_slot() {
        let s = Selection::new("sodium", &overrides("accent", "#00F0ff")).unwrap();
        let p = s.palette.unwrap();
        assert_eq!(p.accent, Rgb(0, 0xf0, 0xff));
        assert_eq!(p.text, SODIUM.text);
    }

    #[test]
    fn errors_name_the_value_and_what_is_valid() {
        let err = |name, o| Selection::new(name, &o).unwrap_err().to_string();
        let e = err("neon", BTreeMap::new());
        assert!(e.contains("\"neon\"") && e.contains("black-ice"), "{e}");
        let e = err("classic", overrides("acent", "#000000"));
        assert!(e.contains("\"acent\"") && e.contains("background"), "{e}");
        for bad in ["00f0ff", "#00f0f", "#00f0fg", "#+0f0ff", "#ñññ"] {
            let e = err("classic", overrides("accent", bad));
            assert!(e.contains(bad) && e.contains("#rrggbb"), "{e}");
        }
        assert!(err("mono", overrides("accent", "#000000")).contains("mono"));
    }
}
