"""Custom rounded monoline lettering for "wair-pods", plus the lockups.

Letters are built on a 100-unit x-height (baseline y=0, x-height y=-100, y down) from capsules and arcs,
traced and fitted like the symbol. Writes wordmark.d / wordmark.box and the lockup SVGs.

python build_wordmark.py <out_dir>
"""
import math, os, sys
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from sdfshape import capsule, circle, arc, smin, contour, fit_loop, to_d

out = sys.argv[1]
T = 10.5          # stroke half-width
XH = 100
RING = (50, -50, 40)
ASC, DESC = -150, 50


def ellipse_arc_pts(cx, cy, rx, ry, a0, a1, n=40):
    return [(cx + rx * math.cos(math.radians(a0 + (a1 - a0) * k / n)),
             cy - ry * math.sin(math.radians(a0 + (a1 - a0) * k / n))) for k in range(n + 1)]


def polyline(x, y, pts, r):
    return min(capsule(x, y, *pts[k], *pts[k + 1], r) for k in range(len(pts) - 1))


def ring(x, y, cx=50):
    return abs(math.hypot(x - cx, y + 50) - 40) - T


S_PTS = ellipse_arc_pts(36, -70.5, 26, 20.5, 38, 270) + ellipse_arc_pts(36, -29.5, 26, 20.5, 90, -142)[1:]

GLYPHS = {
    # name: (sdf(x, y), ink width)
    "w": (lambda x, y: polyline(x, y, [(10, -90), (31, -10), (54, -78), (77, -10), (98, -90)], T), 108),
    "a": (lambda x, y: smin(ring(x, y), capsule(x, y, 90, -90, 90, -10, T), 3), 100),
    "i": (lambda x, y: min(capsule(x, y, 11, -90, 11, -10, T), circle(x, y, 11, -128, 11.5)), 22),
    "r": (lambda x, y: smin(capsule(x, y, 11, -90, 11, -10, T), arc(x, y, 52, -50, 41, 62, 180, T), 3), 82),
    "-": (lambda x, y: capsule(x, y, 10.5, -46, 41.5, -46, T), 52),
    "p": (lambda x, y: smin(ring(x, y), capsule(x, y, 10, -90, 10, DESC, T), 3), 100),
    "o": (lambda x, y: ring(x, y), 100),
    "d": (lambda x, y: smin(ring(x, y), capsule(x, y, 90, ASC, 90, -10, T), 3), 100),
    "s": (lambda x, y: polyline(x, y, S_PTS, T), 72),
}
# space after each glyph (optical spacing: rounds sit closer, stems a little wider)
AFTER = {"w": 18, "a": 22, "i": 20, "r": 14, "-": 14, "p": 20, "o": 20, "d": 24, "s": 0}

text = "wair-pods"
x = 0.0
curves = []
for ch in text:
    f, w = GLYPHS[ch]
    loops = contour(f, -14, -185, w + 14, 75, 0.3)
    for l in loops:
        curves.append(fit_loop([(px + x, py) for px, py in l], 0.15, 0.6))
    x += w + AFTER[ch]
D = to_d(curves)
xs = [p[0] for c in curves for b in c for p in b]; ys = [p[1] for c in curves for b in c for p in b]
box = (min(xs), min(ys), max(xs), max(ys))
os.makedirs(out, exist_ok=True)
open(os.path.join(out, "wordmark.d"), "w").write(D)
open(os.path.join(out, "wordmark.box"), "w").write(" ".join(f"{v:.2f}" for v in box))
print(f"{len(curves)} loops, {sum(len(c) for c in curves)} curves, box {box}")
