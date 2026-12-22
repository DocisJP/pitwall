//! The last look at a pane before Enter: one capture, and nothing read after it.

use anyhow::{Context, Result, bail};

use super::{Ctx, prompt_at_bottom, prompt_marks, require_kind, shell_of};
use crate::config::Config;

/// The pane at one moment.
pub struct Look {
    /// Whether the cursor shows.
    pub cursor: bool,
    pub x: usize,
    pub y: usize,
    pub width: usize,
    /// In copy mode, where keys do not reach the agent.
    pub in_mode: bool,
    pub title: String,
    /// The program in the foreground.
    pub command: String,
    /// The visible rows, so `y` is an index into its lines.
    pub screen: String,
    /// `screen` and the history above it, where a dialog taller than the pane has its question.
    pub recent: String,
}

/// What stands where the agent takes its keys, from one [`Look`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Front {
    /// A dialog, which Enter would answer: what it asks.
    Question(String),
    InputBox,
    /// Neither the input box nor a dialog the kind knows.
    NoInputBox,
    /// The kind does not know what its input box looks like.
    CannotTell,
}

impl Look {
    const FORMAT: &str = "#{cursor_flag} #{cursor_x} #{cursor_y} #{pane_width} #{pane_in_mode} \
                          #{history_size} #{pane_title}";
    /// How many rows of history a look takes, as many as the kinds' own reads.
    const HISTORY: usize = 60;

    /// One tmux call, so the title, the cursor and the screen belong together.
    pub fn at(ctx: &Ctx, name: &str) -> Result<Self> {
        let target = format!("={name}:");
        let show = ["display-message", "-p", "-t", &target];
        let mut args = show.to_vec();
        args.extend([Self::FORMAT, ";"]);
        args.extend(show);
        args.extend(["#{pane_current_command}", ";"]);
        let from = format!("-{}", Self::HISTORY);
        args.extend(["capture-pane", "-p", "-t", &target, "-S", &from]);
        let out = ctx.tmux.run(&args)?;
        Self::parse(&out).context("tmux did not describe the pane")
    }

    pub(super) fn parse(out: &str) -> Option<Self> {
        let (head, rest) = out.split_once('\n')?;
        let (command, recent) = rest.split_once('\n')?;
        let mut fields = head.splitn(7, ' ');
        let mut number = || fields.next()?.parse::<usize>().ok();
        let (cursor, x, y, width) = (number()? == 1, number()?, number()?, number()?);
        let (in_mode, history) = (number()? != 0, number()?);
        let visible = recent
            .split_inclusive('\n')
            .skip(history.min(Self::HISTORY));
        Some(Self {
            cursor,
            x,
            y,
            width,
            in_mode,
            title: fields.next()?.to_owned(),
            command: command.to_owned(),
            screen: visible.collect(),
            recent: recent.to_owned(),
        })
    }

    /// The question any kind may ask, whatever kind the agent is, else what its own kind sees.
    fn front(&self, config: &Config, kind: &super::Kind) -> Front {
        match prompt_at_bottom(&self.recent, &prompt_marks(config)) {
            Some(mark) => Front::Question(mark.to_owned()),
            None => (kind.front)(config, self),
        }
    }
}

/// Refuses when a key would not reach the agent (copy mode, a shell) or would answer a dialog.
/// What it returns is never a [`Front::Question`]. Whoever presses Enter does it right after this,
/// with no other read in between.
pub fn last_look(ctx: &Ctx, name: &str) -> Result<Front> {
    let kind = require_kind(&ctx.config, name)?;
    let look = Look::at(ctx, name)?;
    if look.in_mode {
        bail!("{name}'s pane is in copy mode; leave it (q) and try again");
    }
    if let Some(shell) = shell_of(&look.command) {
        bail!("{name}'s pane runs the shell {shell}, not the agent");
    }
    match look.front(&ctx.config, kind) {
        Front::Question(asks) => bail!("{name} shows a question ({asks}); answer it first"),
        front => Ok(front),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_look_reads_what_tmux_prints() {
        let look = Look::parse("1 2 36 80 0 1 Ready | a b\nnode\nabove\nfirst\n\nlast\n").unwrap();
        assert!(look.cursor && !look.in_mode);
        assert_eq!((look.x, look.y, look.width), (2, 36, 80));
        assert_eq!(
            (look.title.as_str(), look.command.as_str()),
            ("Ready | a b", "node")
        );
        assert_eq!(look.screen, "first\n\nlast\n");
        assert_eq!(look.recent, "above\nfirst\n\nlast\n");
        for bad in [
            "",
            "1 2 36 80 0 0 x\nsh",
            "1 2 36 80 0\nsh\n",
            "1 -2 36 80 0 0 x\nsh\n",
        ] {
            assert!(Look::parse(bad).is_none(), "{bad:?}");
        }
    }
}
