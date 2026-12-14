"""Horizontal and stacked lockups from mark.d and wordmark.d, in colour, reversed, black and white.

python build_lockups.py <dir>
"""
import os, sys

d = sys.argv[1]
mark = open(os.path.join(d, "mark.d")).read()
mb = [float(v) for v in open(os.path.join(d, "mark.box")).read().split()]
word = open(os.path.join(d, "wordmark.d")).read()
wb = [float(v) for v in open(os.path.join(d, "wordmark.box")).read().split()]

INK, PAPER = "#1B1B1F", "#FFFFFF"
DEFS = ('<defs><linearGradient id="wp-g" x1="40" y1="40" x2="216" y2="216" gradientUnits="userSpaceOnUse">'
        '<stop offset="0" stop-color="#5BD0FF"/><stop offset="0.5" stop-color="#1E88FF"/><stop offset="1" stop-color="#0A57E0"/>'
        '</linearGradient><radialGradient id="wp-s" cx="128" cy="70" r="120" gradientUnits="userSpaceOnUse">'
        '<stop offset="0" stop-color="#FFFFFF" stop-opacity="0.32"/><stop offset="1" stop-color="#FFFFFF" stop-opacity="0"/>'
        '</radialGradient></defs>')

mh = mb[3] - mb[1]


def mark_g(scale, x, y, fill):
    """Mark with its box's top-left at (x, y)."""
    t = f'transform="translate({x - mb[0] * scale:.2f} {y - mb[1] * scale:.2f}) scale({scale:.5f})"'
    if fill == "colour":
        return f'<g {t}><path d="{mark}" fill="url(#wp-g)"/><path d="{mark}" fill="url(#wp-s)"/></g>'
    return f'<g {t}><path d="{mark}" fill="{fill}"/></g>'


def word_g(x, baseline, fill):
    return f'<path transform="translate({x - wb[0]:.2f} {baseline:.2f})" d="{word}" fill="{fill}" fill-rule="evenodd"/>'


def svg(w, h, body, colour):
    return (f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {w:.0f} {h:.0f}">\n<title>wair-pods</title>\n'
            + (DEFS + "\n" if colour else "") + body + "\n</svg>\n")


variants = {  # name: (mark fill, word fill)
    "colour": ("colour", INK),
    "reversed": ("colour", PAPER),
    "black": ("#000000", "#000000"),
    "white": ("#FFFFFF", "#FFFFFF"),
}

# horizontal: mark 2.36 x-heights tall (ascender to descender); gap 0.72 x-height
M = 236.0; s = M / mh; gap = 72.0; pad = 0.0
top = -55 - M / 2                           # mark spans ascender to descender, centred a bit above the x-height band
y_min = min(top, wb[1]); y_max = max(top + M, wb[3])
W = M * (mb[2] - mb[0]) / mh + gap + (wb[2] - wb[0])
H = y_max - y_min
base = -y_min
for name, (mf, wf) in variants.items():
    body = mark_g(s, 0, base + top, mf) + "\n" + word_g(M * (mb[2] - mb[0]) / mh + gap, base, wf)
    open(os.path.join(d, f"wair-pods-horizontal-{name}.svg"), "w").write(svg(W, H, body, mf == "colour"))

# stacked: mark 2.6 x-heights tall above the wordmark
M2 = 260.0; s2 = M2 / mh; mw2 = M2 * (mb[2] - mb[0]) / mh; ww = wb[2] - wb[0]
W2 = max(mw2, ww); gap2 = 70.0
H2 = M2 + gap2 + (wb[3] - wb[1])
for name, (mf, wf) in variants.items():
    body = (mark_g(s2, (W2 - mw2) / 2, 0, mf) + "\n"
            + word_g((W2 - ww) / 2, M2 + gap2 - wb[1], wf))
    open(os.path.join(d, f"wair-pods-stacked-{name}.svg"), "w").write(svg(W2, H2, body, mf == "colour"))

# wordmark alone
for name, wf in (("black", "#000000"), ("white", "#FFFFFF"), ("ink", INK)):
    body = word_g(0, -wb[1], wf)
    open(os.path.join(d, f"wair-pods-wordmark-{name}.svg"), "w").write(svg(wb[2] - wb[0], wb[3] - wb[1], body, False))
print("horizontal", round(W), "x", round(H), "· stacked", round(W2), "x", round(H2))
