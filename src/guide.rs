//! The way back, shown while `pitwall` has handed the terminal to an agent's session: a status line
//! that says which keys return, and F12, a key with no prefix chord, that returns.
//!
//! Both are put on that one session for the attach only. What the session had before is kept in
//! a user option on the session itself and restored when no client is left on it, so a session
//! `eng` started is left as it was.
//!
//! The session's `key-table` stays `root` so tmux's prefix (`Ctrl-B` or whatever the server uses)
//! and every root binding work natively. F12 is bound once in `root` with an in-process
//! `if-shell -F` check on the session's `@pitwall_back` option (`detach` outside tmux, `return`
//! inside tmux); on any unguided session F12 passes through to the pane with `send-keys F12`.

use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::app::{self, APP};
use crate::palette::Selection;
use crate::tmux::Tmux;
use crate::views;

/// Where the saved options live while the guide is up.
const SAVED: &str = app::option!("guide");
/// Session option read by the `root` F12 binding: `"detach"` or `"return"`.
pub const BACK_OPTION: &str = app::option!("back");
/// The options the guide changes. `status-format` is changed only when the session does not set
/// it itself: a session's own status lines are left alone.
const STATUS: &str = "status";
const STYLE: &str = "status-style";
const FORMAT: &str = "status-format";
pub const KEY: &str = "F12";

const BACK_DETACH: &str = "detach";
const BACK_RETURN: &str = "return";

#[derive(Debug, Clone, PartialEq)]
pub struct Guide {
    /// The caller runs inside the same tmux server, so an attach is a `switch-client` and the way
    /// back is the last session, not a detach.
    pub inside: bool,
    /// The server's prefix as people write it: `Ctrl-B`.
    pub prefix: String,
    /// The workspace's theme, `mono` under `NO_COLOR`, for the status line.
    pub theme: Selection,
}

#[derive(Debug, Serialize, Deserialize, PartialEq)]
struct Saved {
    /// Unix seconds when the guide went up, so a guide put up a moment ago is not taken down
    /// before its client has arrived.
    at: u64,
    /// Each changed option's own value before, `None` where the session took the global one.
    options: BTreeMap<String, Option<String>>,
}

impl Guide {
    pub fn new(tmux: &Tmux, inside: bool, theme: Selection) -> Result<Self> {
        let prefix = tmux
            .run(&["show-options", "-g", "-v", "prefix"])
            .context("reading the tmux prefix")?;
        Ok(Self {
            inside,
            prefix: key_label(prefix.trim()),
            theme,
        })
    }

    /// `Ctrl-B d or F12`, or `Ctrl-B L or F12` inside tmux.
    pub fn back_keys(&self) -> String {
        let key = if self.inside { "L" } else { "d" };
        format!("{} {key} or {KEY}", self.prefix)
    }

    fn back_action(&self) -> &'static str {
        if self.inside {
            BACK_RETURN
        } else {
            BACK_DETACH
        }
    }

    /// Puts the guide on `name` before an attach. A guide still up from an earlier attach keeps
    /// the options it saved then, which are the session's own.
    pub fn put(&self, tmux: &Tmux, name: &str) -> Result<()> {
        let own_format = tmux.local_option(name, FORMAT)?.is_some();
        let mut saved = match read_saved(tmux, name)? {
            Some(saved) => saved,
            None => {
                let mut options = BTreeMap::new();
                for option in [STATUS, STYLE] {
                    options.insert(option.to_string(), tmux.local_option(name, option)?);
                }
                if !own_format {
                    options.insert(FORMAT.to_string(), None);
                }
                Saved { at: 0, options }
            }
        };
        saved.at = now();
        let json = serde_json::to_string(&saved).context("saving the session's options")?;
        tmux.set_session_option(name, SAVED, &json)?;

        bind_root_f12(tmux)?;
        tmux.set_session_option(name, BACK_OPTION, self.back_action())?;
        if saved.options.contains_key(FORMAT) {
            tmux.set_session_option(name, STATUS, "on")?;
            let style = format!("bg={}", self.theme.tmux(|p| p.surface));
            tmux.set_session_option(name, STYLE, &style)?;
            let line = status_line(&self.back_keys(), &self.theme);
            tmux.set_session_option(name, "status-format[0]", &line)?;
        }
        Ok(())
    }
}

/// Binds F12 in `root` to act only when `@pitwall_back` is set on the current session, and
/// otherwise forward F12 to the pane. `if-shell -F` evaluates the format inside tmux without
/// spawning a shell.
fn bind_root_f12(tmux: &Tmux) -> Result<()> {
    tmux.run(&[
        "bind-key",
        "-T",
        "root",
        KEY,
        "if-shell",
        "-F",
        &format!("#{{==:#{{{BACK_OPTION}}},{BACK_RETURN}}}"),
        "switch-client -l",
        &format!(
            "if-shell -F '#{{==:#{{{BACK_OPTION}}},{BACK_DETACH}}}' detach-client 'send-keys {KEY}'"
        ),
    ])
    .map(drop)
}

/// Attaches to `name` with the way-back guide up, in `theme`, and takes it off on return outside
/// tmux.
pub fn attach(tmux: &Tmux, name: &str, theme: Selection) -> Result<()> {
    if !tmux.has_session(name)? {
        bail!("{name} is not running. Start it with: {APP} start {name}");
    }
    let inside = tmux.is_current_server();
    let g = Guide::new(tmux, inside, theme)?;
    g.put(tmux, name)?;
    let attached = views::attach(tmux, name);
    let taken = if g.inside && attached.is_ok() {
        Ok(())
    } else {
        take_if_unattached(tmux, name).map(drop)
    };
    attached.and(taken)
}

/// Takes the guide off `name` only when no client is attached to it any more, so one client
/// detaching never strips the way-back guide from another client still on the same session.
pub fn take_if_unattached(tmux: &Tmux, name: &str) -> Result<bool> {
    if !tmux.has_session(name)? {
        return Ok(false);
    }
    let attached = tmux.run(&[
        "display-message",
        "-p",
        "-t",
        &format!("={name}:"),
        "#{session_attached}",
    ])?;
    if attached.trim() != "0" {
        return Ok(false);
    }
    take(tmux, name)
}

/// Takes the guide off `name` and puts back what the session had. `Ok(false)` when there was
/// none or the session no longer exists.
pub fn take(tmux: &Tmux, name: &str) -> Result<bool> {
    if !tmux.has_session(name)? {
        return Ok(false);
    }
    let Some(saved) = read_saved(tmux, name)? else {
        return Ok(false);
    };
    for (option, value) in &saved.options {
        match value {
            Some(v) => tmux.set_session_option(name, option, v)?,
            None => tmux.unset_session_option(name, option)?,
        }
    }
    tmux.unset_session_option(name, BACK_OPTION)?;
    tmux.unset_session_option(name, SAVED)?;
    Ok(true)
}

/// Takes the guide off every session no client is on any more, once it is `min_age` seconds old.
/// Returns the sessions it restored.
pub fn take_stale(tmux: &Tmux, min_age: u64) -> Result<Vec<String>> {
    let listing = match tmux.run(&[
        "list-sessions",
        "-F",
        &format!("#{{session_name}}\t#{{session_attached}}\t#{{{SAVED}}}"),
    ]) {
        Ok(l) => l,
        Err(e) if format!("{e:#}").contains("no server running") => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut restored = Vec::new();
    for line in listing.lines() {
        let mut fields = line.splitn(3, '\t');
        let (Some(name), Some(attached), Some(json)) =
            (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        if json.is_empty() || attached != "0" {
            continue;
        }
        let saved: Saved =
            serde_json::from_str(json).with_context(|| format!("reading {SAVED} on {name}"))?;
        if now().saturating_sub(saved.at) >= min_age && take_if_unattached(tmux, name)? {
            restored.push(name.to_string());
        }
    }
    Ok(restored)
}

fn read_saved(tmux: &Tmux, name: &str) -> Result<Option<Saved>> {
    match tmux.session_option(name, SAVED)? {
        None => Ok(None),
        Some(json) => serde_json::from_str(&json)
            .map(Some)
            .with_context(|| format!("reading {SAVED} on {name}")),
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// `C-b` as `Ctrl-B`, `M-a` as `Alt-A`; anything else as tmux wrote it.
pub fn key_label(key: &str) -> String {
    let (modifier, rest) = match key.split_once('-') {
        Some(("C", rest)) => ("Ctrl-", rest),
        Some(("M", rest)) => ("Alt-", rest),
        _ => return key.to_string(),
    };
    format!("{modifier}{}", rest.to_uppercase())
}

/// The status line while attached: the way back on the left, the session's name on the right.
/// Under `mono` every colour is the terminal's own (`default`).
pub fn status_line(back: &str, theme: &Selection) -> String {
    format!(
        "#[fg={text},bg={surface}] #[fg={accent},bold]{APP} ◂#[nobold,fg={text}] {back} \
         back to the panel #[align=right,fg={muted}] #{{session_name}} ",
        text = theme.tmux(|p| p.text),
        surface = theme.tmux(|p| p.surface),
        accent = theme.tmux(|p| p.accent),
        muted = theme.tmux(|p| p.muted),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ThemeConfig;
    use crate::palette::{NEON_RAIN, SODIUM};

    #[test]
    fn prefix_labels() {
        assert_eq!(key_label("C-b"), "Ctrl-B");
        assert_eq!(key_label("C-a"), "Ctrl-A");
        assert_eq!(key_label("M-Space"), "Alt-SPACE");
        assert_eq!(key_label("F1"), "F1");
    }

    #[test]
    fn the_status_line_names_the_keys() {
        let line = status_line("Ctrl-B d or F12", &Selection::MONO);
        assert!(line.contains(&format!("{APP} ◂")), "{line}");
        assert!(line.contains("Ctrl-B d or F12 back to the panel"), "{line}");
        assert!(line.contains("#{session_name}"), "{line}");
    }

    /// The line takes the configured theme's colours, and none at all under `NO_COLOR`.
    #[test]
    fn the_status_line_follows_the_theme_and_no_color() {
        let config = ThemeConfig {
            name: "sodium".into(),
            ..ThemeConfig::default()
        };
        let sodium = status_line("F12", &config.selection(false).unwrap());
        for colour in [SODIUM.text, SODIUM.surface, SODIUM.accent, SODIUM.muted] {
            assert!(sodium.contains(&colour.to_string()), "{colour} in {sodium}");
        }
        assert!(!sodium.contains(&NEON_RAIN.accent.to_string()), "{sodium}");

        let mono = status_line("F12", &config.selection(true).unwrap());
        assert!(!mono.contains("=#"), "{mono}");
        assert!(mono.contains("fg=default,bg=default"), "{mono}");
        assert!(mono.contains("fg=default,bold"), "{mono}");
    }
}
