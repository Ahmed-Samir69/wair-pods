"""Smooth shapes from signed distance fields, traced to compact SVG paths.

field(x, y) < 0 inside. contour() runs marching squares over a box; fit() turns each closed loop
into a few cubic Beziers (Schneider's least-squares fit), so the path stays light.
"""
import math


# ---- primitives (y down, like SVG) ---------------------------------------
def capsule(px, py, ax, ay, bx, by, r):
    pax, pay, bax, bay = px - ax, py - ay, bx - ax, by - ay
    h = max(0.0, min(1.0, (pax * bax + pay * bay) / ((bax * bax + bay * bay) or 1e-12)))
    return math.hypot(pax - bax * h, pay - bay * h) - r


def circle(px, py, cx, cy, r):
    return math.hypot(px - cx, py - cy) - r


def arc(px, py, cx, cy, R, a0, a1, r):
    """Stroke of width 2r along a circle arc from a0 to a1 degrees (counter-clockwise on screen,
    i.e. y up: 0 = right, 90 = top)."""
    dx, dy = px - cx, cy - py
    th = math.degrees(math.atan2(dy, dx))
    span = (a1 - a0) % 360 or 360
    if (th - a0) % 360 <= span:
        return abs(math.hypot(dx, dy) - R) - r
    e0 = (cx + R * math.cos(math.radians(a0)), cy - R * math.sin(math.radians(a0)))
    e1 = (cx + R * math.cos(math.radians(a1)), cy - R * math.sin(math.radians(a1)))
    return min(math.hypot(px - e0[0], py - e0[1]), math.hypot(px - e1[0], py - e1[1])) - r


def smin(a, b, k):
    if k <= 0:
        return min(a, b)
    h = max(k - abs(a - b), 0.0) / k
    return min(a, b) - h * h * k * 0.25


# ---- marching squares ----------------------------------------------------
def contour(field, x0, y0, x1, y1, step):
    nx, ny = int((x1 - x0) / step) + 2, int((y1 - y0) / step) + 2
    F = [[field(x0 + i * step, y0 + j * step) for i in range(nx)] for j in range(ny)]

    def pt(e):
        kind, i, j = e
        if kind == "h":
            f0, f1 = F[j][i], F[j][i + 1]; t = f0 / (f0 - f1)
            return (x0 + (i + t) * step, y0 + j * step)
        f0, f1 = F[j][i], F[j + 1][i]; t = f0 / (f0 - f1)
        return (x0 + i * step, y0 + (j + t) * step)

    adj = {}

    def link(a, b):
        adj.setdefault(a, []).append(b); adj.setdefault(b, []).append(a)

    for j in range(ny - 1):
        for i in range(nx - 1):
            v = (F[j][i] < 0, F[j][i + 1] < 0, F[j + 1][i + 1] < 0, F[j + 1][i] < 0)
            if all(v) or not any(v):
                continue
            edges = [("h", i, j), ("v", i + 1, j), ("h", i, j + 1), ("v", i, j)]
            crossed = [edges[k] for k, (a, b) in enumerate(((0, 1), (1, 2), (2, 3), (3, 0))) if v[a] != v[b]]
            if len(crossed) == 2:
                link(*crossed)
            else:
                c = (F[j][i] + F[j][i + 1] + F[j + 1][i + 1] + F[j + 1][i]) / 4
                if (c < 0) == v[0]:
                    link(edges[0], edges[1]); link(edges[2], edges[3])
                else:
                    link(edges[0], edges[3]); link(edges[1], edges[2])
    loops, seen = [], set()
    for s in adj:
        if s in seen:
            continue
        loop, prev, cur = [s], None, s
        seen.add(s)
        while True:
            nxt = [x for x in adj[cur] if x != prev and (x not in seen or x == s)]
            if not nxt:
                break
            prev, cur = cur, nxt[0]
            if cur == s:
                break
            seen.add(cur); loop.append(cur)
        if len(loop) > 6:
            loops.append([pt(e) for e in loop])
    return loops


def resample(pts, step, smooth=2):
    pts = pts + [pts[0]]
    cum = [0.0]
    for k in range(1, len(pts)):
        cum.append(cum[-1] + math.hypot(pts[k][0] - pts[k - 1][0], pts[k][1] - pts[k - 1][1]))
    total = cum[-1]; m = max(12, int(total / step)); out = []; k = 0
    for q in range(m):
        t = total * q / m
        while cum[k + 1] < t:
            k += 1
        u = (t - cum[k]) / ((cum[k + 1] - cum[k]) or 1e-9)
        out.append((pts[k][0] + u * (pts[k + 1][0] - pts[k][0]), pts[k][1] + u * (pts[k + 1][1] - pts[k][1])))
    for _ in range(smooth):
        N = len(out)
        out = [((out[k - 1][0] + 2 * out[k][0] + out[(k + 1) % N][0]) / 4,
                (out[k - 1][1] + 2 * out[k][1] + out[(k + 1) % N][1]) / 4) for k in range(N)]
    return out


# ---- Schneider curve fitting ---------------------------------------------
def _sub(a, b): return (a[0] - b[0], a[1] - b[1])
def _add(a, b): return (a[0] + b[0], a[1] + b[1])
def _mul(a, s): return (a[0] * s, a[1] * s)
def _dot(a, b): return a[0] * b[0] + a[1] * b[1]


def _norm(a):
    L = math.hypot(*a) or 1e-12
    return (a[0] / L, a[1] / L)


def _q(b, t):
    mt = 1 - t
    return (mt ** 3 * b[0][0] + 3 * mt * mt * t * b[1][0] + 3 * mt * t * t * b[2][0] + t ** 3 * b[3][0],
            mt ** 3 * b[0][1] + 3 * mt * mt * t * b[1][1] + 3 * mt * t * t * b[2][1] + t ** 3 * b[3][1])


def _qp(b, t):
    mt = 1 - t
    return (3 * mt * mt * (b[1][0] - b[0][0]) + 6 * mt * t * (b[2][0] - b[1][0]) + 3 * t * t * (b[3][0] - b[2][0]),
            3 * mt * mt * (b[1][1] - b[0][1]) + 6 * mt * t * (b[2][1] - b[1][1]) + 3 * t * t * (b[3][1] - b[2][1]))


def _qpp(b, t):
    return (6 * (1 - t) * (b[2][0] - 2 * b[1][0] + b[0][0]) + 6 * t * (b[3][0] - 2 * b[2][0] + b[1][0]),
            6 * (1 - t) * (b[2][1] - 2 * b[1][1] + b[0][1]) + 6 * t * (b[3][1] - 2 * b[2][1] + b[1][1]))


def _gen(pts, u, lt, rt):
    p0, p3 = pts[0], pts[-1]
    C = [[0.0, 0.0], [0.0, 0.0]]; X = [0.0, 0.0]
    for p, t in zip(pts, u):
        mt = 1 - t
        a0 = _mul(lt, 3 * mt * mt * t); a1 = _mul(rt, 3 * mt * t * t)
        C[0][0] += _dot(a0, a0); C[0][1] += _dot(a0, a1); C[1][1] += _dot(a1, a1)
        tmp = _sub(p, _q((p0, p0, p3, p3), t))
        X[0] += _dot(a0, tmp); X[1] += _dot(a1, tmp)
    C[1][0] = C[0][1]
    det = C[0][0] * C[1][1] - C[1][0] * C[0][1]
    al = (X[0] * C[1][1] - X[1] * C[0][1]) / det if det else 0
    ar = (C[0][0] * X[1] - C[1][0] * X[0]) / det if det else 0
    seg = math.hypot(*_sub(p0, p3)); eps = 1e-6 * seg
    if al < eps or ar < eps:
        al = ar = seg / 3
    return (p0, _add(p0, _mul(lt, al)), _add(p3, _mul(rt, ar)), p3)


def _chord(pts):
    u = [0.0]
    for k in range(1, len(pts)):
        u.append(u[-1] + math.hypot(*_sub(pts[k], pts[k - 1])))
    return [x / u[-1] for x in u]


def _err(pts, b, u):
    mx, split = 0.0, len(pts) // 2
    for k in range(1, len(pts) - 1):
        d = _sub(_q(b, u[k]), pts[k]); e = _dot(d, d)
        if e > mx:
            mx, split = e, k
    return mx, split


def _reparam(b, pts, u):
    out = []
    for p, t in zip(pts, u):
        d = _sub(_q(b, t), p); qp = _qp(b, t); qpp = _qpp(b, t)
        den = _dot(qp, qp) + _dot(d, qpp)
        out.append(t - _dot(d, qp) / den if den else t)
    return out


def _fit(pts, lt, rt, err):
    if len(pts) == 2:
        d = math.hypot(*_sub(pts[0], pts[1])) / 3
        return [(pts[0], _add(pts[0], _mul(lt, d)), _add(pts[1], _mul(rt, d)), pts[1])]
    u = _chord(pts)
    b = _gen(pts, u, lt, rt)
    mx, split = _err(pts, b, u)
    if mx < err:
        return [b]
    if mx < err * 16:
        for _ in range(20):
            u = _reparam(b, pts, u)
            b = _gen(pts, u, lt, rt)
            mx, split = _err(pts, b, u)
            if mx < err:
                return [b]
    ct = _norm(_sub(pts[split - 1], pts[split + 1]))
    return _fit(pts[:split + 1], lt, ct, err) + _fit(pts[split:], _mul(ct, -1), rt, err)


def fit_loop(loop, tol=0.25, step=1.0):
    """Closed loop -> list of cubic Beziers, smooth at the seam."""
    pts = resample(loop, step)
    # start the loop at its topmost point so the seam sits somewhere calm
    k = min(range(len(pts)), key=lambda i: (pts[i][1], pts[i][0]))
    pts = pts[k:] + pts[:k]
    N = len(pts)
    t0 = _norm(_sub(pts[1], pts[-1]))
    return _fit(pts + [pts[0]], t0, _mul(t0, -1), tol * tol)


def to_d(curves_list, fmt="{:.2f}", tx=0.0, ty=0.0, s=1.0):
    def P(p):
        return fmt.format(p[0] * s + tx) + " " + fmt.format(p[1] * s + ty)
    d = []
    for curves in curves_list:
        d.append("M" + P(curves[0][0]))
        for b in curves:
            d.append("C" + P(b[1]) + " " + P(b[2]) + " " + P(b[3]))
        d.append("Z")
    return "".join(d)


def bbox(curves_list):
    xs = [p[0] for c in curves_list for b in c for p in (b[0], b[3])]
    ys = [p[1] for c in curves_list for b in c for p in (b[0], b[3])]
    return min(xs), min(ys), max(xs), max(ys)
