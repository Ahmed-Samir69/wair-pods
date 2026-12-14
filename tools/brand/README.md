# Logo build scripts

These scripts draw the wair-pods symbol and wordmark (see `docs/brand/README.md`). They use plain Python 3, with no
packages.

Each shape is defined as rounded strokes and circles (signed distance fields). Their joints are blended with a smooth
minimum, the outline is traced with marching squares, and the result is fitted with a small number of cubic Beziers.

| Script | Writes |
| --- | --- |
| `build_mark.py <dir> [tolerance]` | `mark.d` and `mark.box` (path data in a 256 box), and the `wair-pods-symbol*.svg` masters |
| `build_wordmark.py <dir>` | `wordmark.d` and `wordmark.box`, the lettering on a 100-unit x-height (takes about 20 s) |
| `build_lockups.py <dir>` | the `wair-pods-horizontal-*`, `wair-pods-stacked-*` and `wair-pods-wordmark-*` SVGs |
| `sdfshape.py` | Shared code: primitives, tracing and curve fitting |

To rebuild everything into a work folder, then copy the SVGs to `docs/brand/`:

```powershell
python tools/brand/build_mark.py .build/brand
python tools/brand/build_wordmark.py .build/brand
python tools/brand/build_lockups.py .build/brand
```

The geometry constants sit at the top of `build_mark.py` (radii, lean, head position, fillet sizes) and in the
`GLYPHS` table of `build_wordmark.py`. If the symbol changes, also update the `MARK` path in `tools/icon/appicon.js`
(copy it from `mark.d`), then run `tools/make-icon.ps1` to rebuild the app icon.
