# wair-pods logo

<p align="center"><img src="png/wair-pods-horizontal-colour.png" width="480" alt="wair-pods logo"></p>

## The idea

The symbol is one smooth W. Its outer strokes run down and flow back up into two earbud stems, and the two round heads meet
to form the middle peak. W stands for wair and for Windows; the heads and stems say earbuds. It is one continuous shape
with no outlines: every joint is a soft curve, in the rounded, fluid style of Windows 11.

The wordmark is custom lowercase lettering drawn from the same rounded strokes. It is not set in a font, so no font
licence applies.

## Files

| File | Use |
| --- | --- |
| `wair-pods-symbol.svg` | The symbol in colour (gradient). Master for the app icon |
| `wair-pods-symbol-flat.svg` | The symbol in one flat brand blue, for places where gradients don't work (print, embroidery, small UI) |
| `wair-pods-symbol-black.svg`, `-white.svg` | One-colour symbol |
| `wair-pods-horizontal-*.svg` | Symbol + wordmark side by side: `colour` (light backgrounds), `reversed` (dark backgrounds), `black`, `white` |
| `wair-pods-stacked-*.svg` | Symbol above the wordmark, same four variants |
| `wair-pods-wordmark-*.svg` | Wordmark only: `ink`, `black`, `white` |
| `png/` | PNG exports of the above (transparent) |
| `web/` | `favicon.ico`, `favicon.svg`, PNG icons, `site.webmanifest` and `head-snippet.html` for a website |
| `presentation/` | Presentation slides with the logo in use |
| `../logo.png` | The symbol at 512 px, used by the repository README |

The app icon (`src/WPods/Assets/WPods.ico`) is built from the same symbol by `tools/make-icon.ps1`, which runs
`tools/icon/appicon.js`. The tray icon is not the logo: it is the live battery ring drawn by
`src/WPods/Ui/TrayIconRenderer.cs`.

## Colours

| Name | HEX | RGB | Use |
| --- | --- | --- | --- |
| Sky | `#5BD0FF` | 91 208 255 | Gradient start (top left) |
| wair blue | `#1E88FF` | 30 136 255 | Gradient middle; the flat brand colour |
| Deep blue | `#0A57E0` | 10 87 224 | Gradient end (bottom right) |
| Ink | `#1B1B1F` | 27 27 31 | Wordmark on light backgrounds |
| White | `#FFFFFF` | 255 255 255 | Wordmark on dark backgrounds; symbol on a blue tile |

The gradient runs diagonally from the top left to the bottom right, with a faint white sheen at the top. For print, use
the flat version and match wair blue by eye on a proof: no Pantone or CMYK reference has been checked.

## Clear space and minimum size

- Keep free space around the logo at least as wide as one earbud head (about 30% of the symbol's height).
- The symbol works down to 16 px. Below 32 px, use the flat or one-colour version if the background is busy.
- The horizontal lockup needs at least 96 px (or 20 mm) of width, so the wordmark stays readable.

## Backgrounds

- Light or white backgrounds: `colour` lockups, or the symbol in colour.
- Dark backgrounds: `reversed` lockups (symbol in colour, white wordmark).
- Photos or brand-blue backgrounds: `white` versions.

## Don't

- Don't add outlines, drop shadows or bevels: the mark is one flat, smooth shape.
- Don't separate the earbuds from the W, recolour the heads, or move them apart.
- Don't redraw the wordmark in a font, stretch, rotate or re-space it.
- Don't put the colour symbol on a mid-blue background where the gradient disappears: use the white version.
- Don't place the logo next to Apple's or Microsoft's marks in a way that suggests a partnership.

## Rebuilding

The shapes come from scripts in `tools/brand/` (see its README). They build the symbol and the wordmark from rounded
strokes, smooth the joints and fit compact Bezier paths, so the files can be regenerated or adjusted.

## Trademark note

"AirPods" is a trademark of Apple Inc., and "Windows" of Microsoft. The wair-pods name and logo are not affiliated with
either. No trademark search has been made for the name or the mark: do one before a wider public release.
