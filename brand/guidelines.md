# FRACT brand guidelines

FRACT is open-source peer-to-peer computing infrastructure. Its identity should look like an instrument, not a token.

## The mark

The symbol is a square divided into exact, unequal blocks. The large block is the owner's machine, the two smaller blocks are what is kept back. The accent block is the fraction that is rented out.

Construction is on a 100-unit grid: the main block is 0-50 wide, the right column starts at 62 (12-unit channel), the top block ends at 34 and the accent block starts at 46 (12-unit gap). Every channel is 12 units. Do not change proportions, add a fourth block, or round the corners.

## Wordmark

FRACT is drawn as monoline geometric capitals on a 100-unit cap height with a 16-unit stroke. All letters are filled SVG paths; no font is needed to render them. Do not retype the wordmark in a font, do not change its letter order, and do not track it wider or tighter.

## Lockup

Mark and wordmark share the same cap height and baseline. The gap between them is 36 units (0.44 cap height). Use `lockup.svg` or `lockup-dark.svg`; do not rebuild the arrangement by hand.

## Clear space

Keep a clear margin of 25 units (one quarter of the cap height) on every side of the lockup. Nothing else enters that margin.

## Minimum size

- Mark: 16 px on screen (favicon: use `favicon.svg`, which adds an ink tile below 24 px). 8 mm in print.
- Lockup: 120 px wide on screen, 30 mm in print.
- Wordmark alone: 80 px wide.

## Colour

| Role | Name | Hex | Use |
|---|---|---|---|
| Ground (dark) | Ink | `#111519` | Default background, all text on paper |
| Paper (light) | Paper | `#F3F0E8` | Light background, text on ink |
| Accent | Signal | `#D2540F` | The rented-out block only; one accent per layout |
| Neutral 1 | Slate | `#2B3238` | Panels and hairline rules on ink |
| Neutral 2 | Stone | `#8A9299` | Secondary text on ink only |

Measured WCAG 2.x contrast ratios (computed from the sRGB hex values):

| Pair | Ratio | Passes |
|---|---|---|
| Paper on Ink | 16.10 : 1 | AA and AAA for text |
| Ink on Paper | 16.10 : 1 | AA and AAA for text |
| Signal on Ink | 4.38 : 1 | AA for text, AA large; graphics 3:1 |
| Signal on Paper | 3.68 : 1 | Graphics and large text only (AA large); not for body text |
| Stone on Ink | 5.81 : 1 | AA for text |
| Stone on Paper | 2.77 : 1 | Fails. Do not use for text on paper |
| Slate on Ink | 1.41 : 1 | Decorative panels only. Never carries information |

No gradients, no transparency tints of the accent, no glow, no shadows.

## Typography

Open-licence families for documentation and web. Font files are not bundled.

| Family | Licence | Use |
|---|---|---|
| Inter | SIL Open Font License 1.1 | Interface and documentation text |
| IBM Plex Mono | SIL Open Font License 1.1 | Code, commands, numbers in tables |

Sentence case everywhere except the wordmark itself. No uppercase labels, no letter-spaced small caps.

## Do

- Use the SVG files as delivered; use `mark-mono.svg` (currentColor) when one colour is required.
- Put the mark on Ink or Paper, with the accent block as the only coloured element.
- Keep one line of plain descriptor under the lockup if needed: "Peer-to-peer compute, priced by the owner."

## Don't

- Don't add coins, chain links, cubes, hexagons, node networks or orbs.
- Don't use purple or violet anywhere in the brand.
- Don't rotate, skew, outline, animate the wordmark letters separately, or add effects.
- Don't place the mark on a busy photo or a gradient.
- Don't invent status lines, counters or metrics in brand material.
- Don't use the accent for body text on Paper.
