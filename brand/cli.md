# FRACT in the terminal

## Colour

The accent is `#D2540F`.

- ANSI 256: index **166** (`\e[38;5;166m`), the nearest cube colour, rgb(215,95,0).
- Truecolor: `\e[38;2;210;84;15m`.

Use the accent only for the rented-out fraction in the mark, the active item in a selection, or a single emphasised value. Everything else is the terminal's default foreground.

## Mark

Five lines at most. The left column is the owner's block, the top-right is kept back, the bottom-right is the rented fraction (accent colour, 166).

```
█████ ███
█████ ███
█████
█████ ███
█████ ███
```

Plain-ASCII fallback for terminals without block glyphs:

```
#####  ###
#####  ###
#####
#####  ###
#####  ###
```

The bottom-right block is the accent when colour is on. Without colour it stays the same shape; do not add a marker.

## Wordmark

Write `FRACT` in bold default foreground. Do not colour it.

## Tables

- Plain columns separated by two spaces. No vertical rules, no box-drawing grids.
- Header row in bold, sentence case, no underline.
- Right-align numbers. Left-align text.
- Keep values in IBM Plex Mono (or the terminal's monospace font); never simulate fonts with Unicode art.

## Status words

Use exactly these words, lowercase, with no icons, emoji or counters:

- `ok`: the operation completed.
- `warn`: completed with a condition the user should read.
- `fail`: did not complete; the reason follows on the same line.
- `wait`: in progress, no output yet.

Colour rules: `ok` default foreground, `warn` accent, `fail` accent and bold. Never use red or green.

Do not print progress bars, spinners or fake dashboards.

## NO_COLOR

- If the `NO_COLOR` environment variable is set to any non-empty value (see no-color.org), emit no ANSI colour or style codes at all. The mark still renders with the same block glyphs.
- `--no-color` has the same effect.
- When stdout is not a terminal, emit no colour codes.
- Status words and the mark keep their text; colour is never the only carrier of meaning.
