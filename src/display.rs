//! Text from agents, screens and other tools, made safe to print to a terminal.

/// `text` with every C0 control, DEL and C1 control replaced by U+FFFD, so no escape sequence
/// reaches the terminal. Newline and tab are kept only when `multiline`: in a one-line field
/// a newline would forge a line of its own. One char becomes one char, so widths stay the
/// same; sanitize before cutting, so a cut never leaves a sequence open.
pub fn display_safe(text: &str, multiline: bool) -> String {
    text.chars()
        .map(|c| match c {
            '\n' | '\t' if multiline => c,
            c if c.is_control() => char::REPLACEMENT_CHARACTER,
            c => c,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_characters_are_replaced() {
        let cases = [
            ("plain text, ünïcode", "plain text, ünïcode"),
            ("title \x1b]0;pwned\x07", "title \u{fffd}]0;pwned\u{fffd}"),
            (
                "clip \x1b]52;c;eA==\x1b\\",
                "clip \u{fffd}]52;c;eA==\u{fffd}\\",
            ),
            ("forged\rline", "forged\u{fffd}line"),
            ("csi \u{9b}2J", "csi \u{fffd}2J"),
            ("del \x7f nul \0", "del \u{fffd} nul \u{fffd}"),
        ];
        for (text, want) in cases {
            assert_eq!(display_safe(text, true), want, "{text:?}");
            assert_eq!(display_safe(text, false), want, "{text:?}");
        }
    }

    #[test]
    fn newlines_and_tabs_pass_only_when_multiline() {
        assert_eq!(display_safe("a\n\tb", true), "a\n\tb");
        assert_eq!(display_safe("a\n\tb", false), "a\u{fffd}\u{fffd}b");
    }
}
