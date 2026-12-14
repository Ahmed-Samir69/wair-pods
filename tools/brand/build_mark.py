"""wair-pods symbol: one smooth piece. Writes mark.d (path data in a 256 box, centred) and the SVG masters.

python build_mark.py <out_dir> [tol]
"""
import math, os, sys
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from sdfshape import capsule, circle, smin, contour, fit_loop, to_d

out = sys.argv[1]
tol = float(sys.argv[2]) if len(sys.argv) > 2 else 0.3

# geometry on the 256 grid (left half; the right half is its mirror)
R_OUT, R_STEM, R_HEAD = 16.0, 11.0, 25.0
TOP, BOT, BOT_X, LEAN = 56.0, 198.0, 74.0, 15.0
HEAD = (102.0, 86.0)
STEM_TOP = (93.0, 100.0)
K, K_SH, K_HEADS = 12.0, 9.0, 8.0
TOP_X = BOT_X - (BOT - TOP) * math.tan(math.radians(LEAN))


def half(x, y):
    d = smin(capsule(x, y, TOP_X, TOP, BOT_X, BOT, R_OUT), capsule(x, y, BOT_X, BOT, *STEM_TOP, R_STEM), K)
    return smin(d, circle(x, y, *HEAD, R_HEAD), K_SH)


def field(x, y):
    return smin(half(x, y), half(256 - x, y), K_HEADS)


loops = contour(field, 0, 0, 256, 256, 0.25)
xs = [p[0] for l in loops for p in l]; ys = [p[1] for l in loops for p in l]
tx, ty = 128 - (min(xs) + max(xs)) / 2, 128 - (min(ys) + max(ys)) / 2
# optical centre: a hair above the geometric centre
ty -= 2
curves = [fit_loop(l, tol) for l in loops]
D = to_d(curves, tx=tx, ty=ty)
n = sum(len(c) for c in curves)
box = (min(xs) + tx, min(ys) + ty, max(xs) + tx, max(ys) + ty)

GRAD = ('<linearGradient id="wp-g" x1="40" y1="40" x2="216" y2="216" gradientUnits="userSpaceOnUse">'
        '<stop offset="0" stop-color="#5BD0FF"/><stop offset="0.5" stop-color="#1E88FF"/><stop offset="1" stop-color="#0A57E0"/>'
        '</linearGradient>'
        '<radialGradient id="wp-s" cx="128" cy="70" r="120" gradientUnits="userSpaceOnUse">'
        '<stop offset="0" stop-color="#FFFFFF" stop-opacity="0.32"/><stop offset="1" stop-color="#FFFFFF" stop-opacity="0"/>'
        '</radialGradient>')


def svg(body, defs=""):
    return ('<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 256 256">\n<title>wair-pods</title>\n'
            + (f"<defs>{defs}</defs>\n" if defs else "") + body + "\n</svg>\n")


os.makedirs(out, exist_ok=True)
open(os.path.join(out, "mark.d"), "w").write(D)
open(os.path.join(out, "mark.box"), "w").write(" ".join(f"{v:.2f}" for v in box))
open(os.path.join(out, "wair-pods-symbol.svg"), "w").write(
    svg(f'<path d="{D}" fill="url(#wp-g)"/>\n<path d="{D}" fill="url(#wp-s)"/>', GRAD))
open(os.path.join(out, "wair-pods-symbol-flat.svg"), "w").write(svg(f'<path d="{D}" fill="#1E88FF"/>'))
open(os.path.join(out, "wair-pods-symbol-black.svg"), "w").write(svg(f'<path d="{D}" fill="#000000"/>'))
open(os.path.join(out, "wair-pods-symbol-white.svg"), "w").write(svg(f'<path d="{D}" fill="#FFFFFF"/>'))
print(f"{len(loops)} loop(s), {n} curves, box {box}")
