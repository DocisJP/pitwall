#!/usr/bin/env python3
"""Turns `tmux capture-pane -e -p -N` dumps into one HTML page of terminal windows.

Prints the page size as `WIDTH HEIGHT` in CSS pixels, for a headless browser's window.
"""

import argparse
import html
import math
import re
import sys
import unicodedata
from dataclasses import dataclass, replace
from pathlib import Path

PAGE_BG = "#0b0d12"
TERM_BG = "#12141a"
TERM_FG = "#d5d8df"
# Menlo's advance and line height, in ems: the box-drawing glyphs join at this line height.
ADVANCE = 0.60205
LINE = 1.17
MARGIN, PADDING, GAP, CAPTION = 24, 16, 20, 30

SGR = re.compile(r"\x1b\[([0-9;:]*)m")


@dataclass(frozen=True)
class Style:
    fg: str | None = None
    bg: str | None = None
    bold: bool = False
    dim: bool = False
    underline: bool = False
    reverse: bool = False

    def colours(self) -> tuple[str | None, str | None]:
        """Foreground and background as drawn, after reverse video."""
        if self.reverse:
            return self.bg or TERM_BG, self.fg or TERM_FG
        return self.fg, self.bg

    def css(self) -> str:
        """The text's rules. The background is drawn apart, by `fills`."""
        fg, bg = self.colours()
        rules = []
        if self.dim:
            rules.append(f"color:color-mix(in srgb,{fg or TERM_FG} 60%,{bg or TERM_BG})")
        elif fg:
            rules.append(f"color:{fg}")
        if self.bold:
            rules.append("font-weight:bold")
        if self.underline:
            rules.append("text-decoration:underline")
        return ";".join(rules)


def indexed(n: int) -> str:
    """The xterm colour of a 256-colour index."""
    base = [
        "000000",
        "cd0000",
        "00cd00",
        "cdcd00",
        "0000ee",
        "cd00cd",
        "00cdcd",
        "e5e5e5",
        "7f7f7f",
        "ff0000",
        "00ff00",
        "ffff00",
        "5c5cff",
        "ff00ff",
        "00ffff",
        "ffffff",
    ]
    if n < 16:
        return f"#{base[n]}"
    if n < 232:
        levels = (0, 95, 135, 175, 215, 255)
        n -= 16
        return f"#{levels[n // 36]:02x}{levels[n // 6 % 6]:02x}{levels[n % 6]:02x}"
    grey = 8 + 10 * (n - 232)
    return f"#{grey:02x}{grey:02x}{grey:02x}"


def apply(style: Style, params: str) -> Style:
    """The style after one SGR sequence. A code it does not know is an error, not a guess."""
    codes = iter(int(p or 0) for p in re.split("[;:]", params))
    for code in codes:
        match code:
            case 0:
                style = Style()
            case 1:
                style = replace(style, bold=True)
            case 2:
                style = replace(style, dim=True)
            case 4:
                style = replace(style, underline=True)
            case 7:
                style = replace(style, reverse=True)
            case 22:
                style = replace(style, bold=False, dim=False)
            case 24:
                style = replace(style, underline=False)
            case 27:
                style = replace(style, reverse=False)
            case 39:
                style = replace(style, fg=None)
            case 49:
                style = replace(style, bg=None)
            case 38 | 48:
                match next(codes):
                    case 2:
                        rgb = (next(codes), next(codes), next(codes))
                        colour = "#{:02x}{:02x}{:02x}".format(*rgb)
                    case 5:
                        colour = indexed(next(codes))
                    case mode:
                        raise ValueError(f"unsupported colour mode {mode} in SGR {params!r}")
                style = replace(style, **{"fg" if code == 38 else "bg": colour})
            case _:
                raise ValueError(f"unsupported SGR code {code} in {params!r}")
    return style


def parse(text: str) -> list[list[tuple[Style, str]]]:
    """Rows of (style, text) runs. tmux carries the style over line breaks, so this does too."""
    style = Style()
    rows = []
    for line in text.rstrip("\n").split("\n"):
        runs = []
        for i, part in enumerate(SGR.split(line)):
            if i % 2:
                style = apply(style, part)
            elif part:
                if "\x1b" in part:
                    raise ValueError(f"unsupported escape sequence in {part!r}")
                runs.append((style, part))
        rows.append(runs)
    return rows


def width_of(char: str) -> int:
    return 2 if unicodedata.east_asian_width(char) in "WF" else 1


def place(style: Style, col: int, text: str, width: int) -> str:
    return f'<span style="left:{col}ch;width:{width}ch;{style.css()}">{html.escape(text)}</span>'


def fills(runs: list[tuple[Style, str]]) -> list[tuple[int, str]]:
    """Where each stretch of one background starts, and its colour; the row ends in TERM_BG.

    Each fill is drawn from its start to the end of the row and the next one covers it, so no two
    fills only touch. Side by side, Chrome rounds `left` and `width` apart and can leave a pixel
    between them, through which the page shows (#19, white-noise).
    """
    col, starts = 0, [(0, TERM_BG)]
    for style, text in runs:
        bg = style.colours()[1] or TERM_BG
        if bg != starts[-1][1]:
            starts.append((col, bg))
        col += sum(width_of(c) for c in text)
    if starts[-1][1] != TERM_BG:
        starts.append((col, TERM_BG))
    return starts


def terminal(rows: list[list[tuple[Style, str]]], cols: int) -> str:
    """Every stretch of ASCII, and every other glyph on its own, is placed at its column, so
    neither rounding nor a fallback font with another advance can shift what follows."""
    lines = []
    for runs in rows:
        spans = [
            f'<span style="left:{col}ch;right:0;background:{bg}"></span>' for col, bg in fills(runs)
        ]
        col = 0
        for style, text in runs:
            for piece in re.findall(r"[\x20-\x7e]+|.", text):
                width = len(piece) if piece.isascii() else width_of(piece)
                spans.append(place(style, col, piece, width))
                col += width
        lines.append(f"<div>{''.join(spans)}</div>")
    return f'<div class="term" style="width:{cols}ch">{"".join(lines)}</div>'


def columns_used(rows: list[list[tuple[Style, str]]]) -> int:
    return max(sum(width_of(c) for _, t in runs for c in t) for runs in rows)


def page(captures: list[tuple[str, str]], per_row: int, width: int) -> tuple[str, int]:
    """The HTML of `captures` (caption, ANSI text) laid out `per_row` across, and its height."""
    screens = [(caption, parse(text)) for caption, text in captures]
    cols = max(columns_used(rows) for _, rows in screens)
    lines = max(len(rows) for _, rows in screens)
    tile = (width - 2 * MARGIN - (per_row - 1) * GAP) // per_row
    # Rounded down to a tenth so that `cols` cells never overflow the tile.
    font = math.floor((tile - 2 * PADDING) / (cols * ADVANCE) * 10) / 10
    line = round(font * LINE)
    captioned = any(caption for caption, _ in screens)
    tile_height = lines * line + 2 * PADDING + (CAPTION if captioned else 0)
    across = math.ceil(len(screens) / per_row)
    height = 2 * MARGIN + across * tile_height + (across - 1) * GAP

    figures = []
    for caption, rows in screens:
        label = f"<figcaption>{html.escape(caption)}</figcaption>" if caption else ""
        figures.append(f"<figure>{label}{terminal(rows, cols)}</figure>")
    css = f"""
*{{margin:0;padding:0;box-sizing:border-box}}
body{{width:{width}px;background:{PAGE_BG};padding:{MARGIN}px;display:flex;flex-wrap:wrap;
justify-content:center;gap:{GAP}px;font-family:Menlo,"DejaVu Sans Mono",monospace}}
figure{{width:{tile}px}}
figcaption{{height:{CAPTION}px;color:{TERM_FG};font-size:16px;text-align:center}}
.term{{box-sizing:content-box;margin:0 auto;padding:{PADDING}px;background:{TERM_BG};color:{TERM_FG};border-radius:10px;font-size:{font}px;
line-height:{line}px;white-space:pre;font-variant-ligatures:none}}
.term div{{position:relative;height:{line}px}}
.term span{{position:absolute;top:0;height:{line}px;text-align:center}}
"""
    body = "".join(figures)
    return f'<!doctype html><meta charset="utf-8"><style>{css}</style><body>{body}', height


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("captures", nargs="+", metavar="[CAPTION=]FILE")
    parser.add_argument("-o", "--output", type=Path, required=True)
    parser.add_argument("--per-row", type=int, default=1)
    parser.add_argument("--width", type=int, default=1400)
    args = parser.parse_args()

    captures = []
    for spec in args.captures:
        caption, _, path = spec.rpartition("=")
        captures.append((caption, Path(path).read_text(encoding="utf-8")))
    document, height = page(captures, args.per_row, args.width)
    args.output.write_text(document, encoding="utf-8")
    print(args.width, height)
    return 0


if __name__ == "__main__":
    sys.exit(main())
