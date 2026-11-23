#!/usr/bin/env python3
"""README image kit: shared look for every repo's banner and figures.

Copy this whole file into <repo>/assets/build/gen.py, then add the repo's own
hero() (and any extra figure functions) at the bottom and list them in BUILDERS.
Each figure is ONE layout function fed a theme dict, so the dark and light
variants share geometry exactly and differ only in colour.

Run from the repo root:  python3 assets/build/gen.py
Writes assets/<name>-dark.svg and assets/<name>-light.svg.
Standard library only.
"""
import math
import os
import sys

OUT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))

SANS = ('-apple-system, BlinkMacSystemFont, "Segoe UI", "Helvetica Neue", Arial, '
        '"PingFang SC", "Hiragino Sans GB", "Microsoft YaHei", "Noto Sans CJK SC", sans-serif')
MONO = 'ui-monospace, SFMono-Regular, Menlo, Consolas, monospace'

# Same palette as claude-code-model-routing, plus one blue: the app draws Claude in
# orange and Codex in blue, so the figures do the same (clay = Claude, blue = Codex).
# #6a9bcc is 6.1:1 on #181818; #3b6a99 is 5.4:1 on #faf9f5.
THEMES = {
    "dark": dict(
        bg="#181818", panel="#212121", hair="#2f2f2f",
        text="#ecece8", muted="#9b9a94",
        clay="#d97757", sage="#9bb07c", blue="#6a9bcc",
        grid="#2a2a2a", axis="#4b4a46", conn="#5a5955", dots="#3b3b39", node="#333332",
        band="#ecece8", band_op="0.055", band_label="#9b9a94",
    ),
    "light": dict(
        bg="#faf9f5", panel="#ffffff", hair="#e6e3d9",
        text="#1f1e1c", muted="#6f6d66",
        clay="#b3532f", sage="#5f7347", blue="#3b6a99",
        grid="#ebe8df", axis="#c4c0b4", conn="#c4bfb2", dots="#dcd8cd", node="#dedacf",
        band="#1f1e1c", band_op="0.045", band_label="#67655e",
    ),
}

# Hero geometry (keep identical across repos so the profile reads as one set)
HERO_W, HERO_H = 1280, 420
LEFT_X = 72                 # eyebrow / tagline x; title sits 4px left of it
TITLE_MAX_W = 560           # title must end before x = 632
RIGHT_X0, RIGHT_X1 = 660, 1216   # right-hand diagram lives in this band
DIAG_Y0, DIAG_Y1 = 56, 364


def esc(s):
    return str(s).replace("&", "&amp;").replace("<", "&lt;").replace(">", "&gt;")


def svg_open(w, h, title, desc=None):
    out = [
        '<?xml version="1.0" encoding="UTF-8"?>',
        f'<svg xmlns="http://www.w3.org/2000/svg" width="{w}" height="{h}" '
        f'viewBox="0 0 {w} {h}" role="img" aria-labelledby="t">',
        f'<title id="t">{esc(title)}</title>',
    ]
    if desc:
        out.append(f"<desc>{esc(desc)}</desc>")
    return out


def base_style(t, extra=""):
    return f"""<style>
.sans {{ font-family: {SANS}; }}
.mono {{ font-family: {MONO}; }}
.tx {{ fill: {t['text']}; }}
.mu {{ fill: {t['muted']}; }}
.clay {{ fill: {t['clay']}; }}
.sage {{ fill: {t['sage']}; }}
.blue {{ fill: {t['blue']}; }}
.eyebrow {{ font-size: 22px; letter-spacing: 4px; }}
.title {{ font-weight: 700; letter-spacing: -1.5px; }}
.tag {{ font-size: 28px; }}
.node {{ font-size: 24px; font-weight: 600; }}
.sub {{ font-size: 22px; }}
.cap {{ font-size: 22px; }}
.small {{ font-size: 20px; }}
.num {{ font-variant-numeric: tabular-nums; }}
{extra}</style>"""


def card(w, h, t):
    # 1px hairline border drawn on the half-pixel so it stays crisp.
    return (f'<rect x="0.5" y="0.5" width="{w - 1}" height="{h - 1}" rx="20" '
            f'fill="{t["bg"]}" stroke="{t["hair"]}" stroke-width="1"/>')


def hero_left(eyebrow, title, taglines, title_size=76):
    """Left block of the hero: mono eyebrow, big wordmark, up to 3 tagline lines.

    eyebrow: short category in CAPS, e.g. "MACOS MENU-BAR APP" (<= ~24 chars)
    title:   the wordmark, usually the repo name or a shorter form of it
    taglines: 1-3 short lines (<= ~34 characters each at 28px)
    title_size: lower it (min 56) if the title would pass TITLE_MAX_W.
    """
    out = [f'<text class="mono eyebrow mu" x="{LEFT_X}" y="104">{esc(eyebrow)}</text>',
           f'<text class="sans title tx" x="{LEFT_X - 4}" y="190" '
           f'style="font-size:{title_size}px">{esc(title)}</text>']
    for i, line in enumerate(taglines[:3]):
        out.append(f'<text class="sans tag mu" x="{LEFT_X}" y="{250 + 40 * i}">{esc(line)}</text>')
    return out


# ---------------------------------------------------------------- primitives
def node(t, x, y, w, h, label, sub=None, dot="clay", rx=14):
    """Rounded panel with a coloured dot, a bold label and an optional muted sub-line.
    (x, y) is the top-left corner. Height 48 fits a label only; 100 fits label + sub."""
    out = [f'<rect x="{x}" y="{y}" width="{w}" height="{h}" rx="{rx}" '
           f'fill="{t["panel"]}" stroke="{t["node"]}" stroke-width="1.5"/>']
    if sub is None:
        cy = y + h / 2
        if dot:
            out.append(f'<circle cx="{x + 22}" cy="{cy}" r="5" fill="{t[dot]}"/>')
        out.append(f'<text class="sans node tx" x="{x + (36 if dot else 20)}" y="{cy + 8}">{esc(label)}</text>')
    else:
        if dot:
            out.append(f'<circle cx="{x + 22}" cy="{y + 32}" r="5" fill="{t[dot]}"/>')
        out.append(f'<text class="sans node tx" x="{x + (36 if dot else 20)}" y="{y + 40}">{esc(label)}</text>')
        out.append(f'<text class="sans sub mu" x="{x + (36 if dot else 20)}" y="{y + 72}">{esc(sub)}</text>')
    return out


def curve(x1, y1, x2, y2, stem=22):
    """Horizontal S-curve connector path data from (x1,y1) to (x2,y2)."""
    s = x1 + stem
    c = (s + x2) / 2
    return f"M{x1} {y1} H{s} C{c} {y1} {c} {y2} {x2} {y2}"


def connectors(t, paths, width=2):
    out = [f'<g fill="none" stroke="{t["conn"]}" stroke-width="{width}" '
           'stroke-linecap="round" stroke-linejoin="round">']
    out += [f'<path d="{d}"/>' for d in paths]
    out.append("</g>")
    return out


def bar(t, x, y, w, h, frac, color="clay", track=True, rx=None):
    """Horizontal meter: a recessive track plus a filled part (0..1, may exceed 1)."""
    rx = h / 2 if rx is None else rx
    out = []
    if track:
        out.append(f'<rect x="{x}" y="{y}" width="{w}" height="{h}" rx="{rx}" fill="{t["grid"]}"/>')
    fw = max(h, w * frac)
    out.append(f'<rect x="{x}" y="{y}" width="{fw:.1f}" height="{h}" rx="{rx}" fill="{t[color]}"/>')
    return out


def arc_path(cx, cy, r, a0, a1):
    """SVG arc path, angles in degrees (0 = 3 o'clock, clockwise positive)."""
    x0, y0 = cx + r * math.cos(math.radians(a0)), cy + r * math.sin(math.radians(a0))
    x1, y1 = cx + r * math.cos(math.radians(a1)), cy + r * math.sin(math.radians(a1))
    large = 1 if abs(a1 - a0) > 180 else 0
    sweep = 1 if a1 > a0 else 0
    return f"M{x0:.1f} {y0:.1f} A{r} {r} 0 {large} {sweep} {x1:.1f} {y1:.1f}"


def monotone(xs, ys, step=0.25):
    """Fritsch-Carlson monotone cubic interpolation, sampled every `step`."""
    n = len(xs)
    d = [(ys[i + 1] - ys[i]) / (xs[i + 1] - xs[i]) for i in range(n - 1)]
    m = [d[0]] + [0.0] * (n - 2) + [d[-1]]
    for i in range(1, n - 1):
        m[i] = 0.0 if d[i - 1] * d[i] <= 0 else (d[i - 1] + d[i]) / 2
    for i in range(n - 1):
        if d[i] == 0:
            m[i] = m[i + 1] = 0.0
            continue
        a, b = m[i] / d[i], m[i + 1] / d[i]
        h = a * a + b * b
        if h > 9:
            tau = 3 / math.sqrt(h)
            m[i], m[i + 1] = tau * a * d[i], tau * b * d[i]
    out = []
    for i in range(n - 1):
        x0, x1, y0, y1 = xs[i], xs[i + 1], ys[i], ys[i + 1]
        hh = x1 - x0
        k = max(1, int(round(hh / step)))
        for j in range(k):
            tt = j / k
            h00 = 2 * tt**3 - 3 * tt**2 + 1
            h10 = tt**3 - 2 * tt**2 + tt
            h01 = -2 * tt**3 + 3 * tt**2
            h11 = tt**3 - tt**2
            out.append((x0 + tt * hh, h00 * y0 + h10 * hh * m[i] + h01 * y1 + h11 * hh * m[i + 1]))
    out.append((xs[-1], ys[-1]))
    return out


def terminal(t, title, lines, markup=None, W=1280, bar_h=60, lh=35, size=23):
    """Terminal-window figure. `lines` are plain strings copied VERBATIM from the repo
    (README code blocks or real program output already in the repo, never invented).
    `markup(i, line)` may return inner markup for colouring a line (escape text with esc)."""
    first = bar_h + 56
    H = first + lh * (len(lines) - 1) + 46
    s = svg_open(W, H, f"Terminal: {title}. " + " / ".join(lines)[:600])
    s.append(base_style(t, f".term {{ font-size: {size}px; white-space: pre; }}\n"
                           ".wtitle { font-size: 22px; font-weight: 500; }\n"))
    s.append(f'<defs><clipPath id="win"><rect x="0.5" y="0.5" width="{W - 1}" '
             f'height="{H - 1}" rx="20"/></clipPath></defs>')
    s.append(card(W, H, t))
    s.append(f'<rect x="0" y="0" width="{W}" height="{bar_h}" fill="{t["panel"]}" clip-path="url(#win)"/>')
    s.append(f'<line x1="0" y1="{bar_h - 0.5}" x2="{W}" y2="{bar_h - 0.5}" stroke="{t["hair"]}" stroke-width="1"/>')
    s.append(f'<rect x="0.5" y="0.5" width="{W - 1}" height="{H - 1}" rx="20" fill="none" '
             f'stroke="{t["hair"]}" stroke-width="1"/>')
    for k in range(3):
        s.append(f'<circle cx="{38 + 26 * k}" cy="{bar_h / 2}" r="7" fill="{t["dots"]}"/>')
    s.append(f'<text class="sans wtitle mu" x="{W / 2}" y="{bar_h / 2 + 8}" text-anchor="middle">{esc(title)}</text>')
    for i, line in enumerate(lines):
        inner = markup(i, line) if markup else esc(line)
        if markup is None and line.startswith("$ "):
            inner = f'<tspan class="mu">$</tspan>{esc(line[1:])}'
        s.append(f'<text class="mono term tx" xml:space="preserve" x="48" y="{first + lh * i}">{inner}</text>')
    s.append("</svg>")
    return "\n".join(s) + "\n"


# ------------------------------------------------------------------ writer
def write_all(builders):
    """builders: {"hero": fn(t) -> svg string, ...}. Writes <name>-{dark,light}.svg."""
    for name, fn in builders.items():
        for mode, t in THEMES.items():
            path = os.path.join(OUT, f"{name}-{mode}.svg")
            with open(path, "w", encoding="utf-8") as f:
                f.write(fn(t))
            print("wrote", os.path.relpath(path))


# ============================================================================
# Token Counter figures
# ============================================================================
def mono_node(t, x, y, w, h, label, sub, dot="clay", rx=14):
    """Panel with a dot, a bold label and a monospace sub-line (paths, endpoints)."""
    tx = x + (36 if dot else 22)
    out = [f'<rect x="{x}" y="{y}" width="{w}" height="{h}" rx="{rx}" '
           f'fill="{t["panel"]}" stroke="{t["node"]}" stroke-width="1.5"/>']
    if dot:
        out.append(f'<circle cx="{x + 22}" cy="{y + h / 2 - 15}" r="5" fill="{t[dot]}"/>')
    out.append(f'<text class="sans node tx" x="{tx}" y="{y + h / 2 - 7}">{esc(label)}</text>')
    out.append(f'<text class="mono sub mu" x="{tx}" y="{y + h / 2 + 25}">{esc(sub)}</text>')
    return out


def spark_path(xs, ys, x0, x1, y0, y1, vmax):
    """Polyline through a monotone-free smooth curve (Catmull-Rom as cubic Beziers)."""
    n = len(ys)
    px_ = [x0 + (x1 - x0) * i / (n - 1) for i in range(n)]
    py_ = [y1 - (y1 - y0) * v / vmax for v in ys]
    d = f"M{px_[0]:.1f} {py_[0]:.1f}"
    for i in range(n - 1):
        p0 = (px_[max(i - 1, 0)], py_[max(i - 1, 0)])
        p1 = (px_[i], py_[i])
        p2 = (px_[i + 1], py_[i + 1])
        p3 = (px_[min(i + 2, n - 1)], py_[min(i + 2, n - 1)])
        c1 = (p1[0] + (p2[0] - p0[0]) / 6, p1[1] + (p2[1] - p0[1]) / 6)
        c2 = (p2[0] - (p3[0] - p1[0]) / 6, p2[1] - (p3[1] - p1[1]) / 6)
        c1 = (c1[0], min(max(c1[1], y0), y1))
        c2 = (c2[0], min(max(c2[1], y0), y1))
        d += f" C{c1[0]:.1f} {c1[1]:.1f} {c2[0]:.1f} {c2[1]:.1f} {p2[0]:.1f} {p2[1]:.1f}"
    return d, (px_[-1], py_[-1])


# Illustrative shapes only (no values are printed anywhere in the figure).
SPARK_CLAUDE = [3.2, 3.8, 4.7, 5.0, 4.7, 5.6, 6.7, 7.0, 6.7, 7.6, 8.7, 9.0, 9.8, 10.9]
SPARK_CODEX = [1.3, 1.6, 2.2, 2.4, 2.2, 2.6, 3.1, 2.9, 3.2, 3.7, 3.5, 4.0, 4.5, 4.9]


def hero(t):
    W, H = HERO_W, HERO_H
    s = svg_open(W, H, "Token Counter: Claude Code logs (~/.claude) and Codex logs (~/.codex) "
                       "feed one menu-bar popover with a 14-day spend sparkline for each provider "
                       "and official 5-hour and weekly limit meters for both.")
    s.append(base_style(t))
    s.append(card(W, H, t))
    s += hero_left("MACOS MENU-BAR APP", "Token Counter",
                   ["Claude Code + Codex, side by side.",
                    "Per-model cost, 14-day sparkline.",
                    "Official 5-hour and weekly limits."])

    # Two sources fan in to one popover.
    src_x, src_w, src_h = 668, 220, 100
    cys = [134, 286]
    pan_x, pan_y, pan_w, pan_h = 968, 64, 240, 292
    join_y = pan_y + pan_h / 2
    s += connectors(t, [curve(src_x + src_w, cy, pan_x, join_y) for cy in cys])
    s += mono_node(t, src_x, cys[0] - src_h / 2, src_w, src_h, "Claude Code", "~/.claude", dot="clay")
    s += mono_node(t, src_x, cys[1] - src_h / 2, src_w, src_h, "Codex", "~/.codex", dot="blue")

    # The popover.
    s.append(f'<rect x="{pan_x}" y="{pan_y}" width="{pan_w}" height="{pan_h}" rx="18" '
             f'fill="{t["panel"]}" stroke="{t["node"]}" stroke-width="1.5"/>')
    ix0, ix1 = pan_x + 24, pan_x + pan_w - 24
    s.append(f'<text class="mono small mu" x="{ix0}" y="{pan_y + 42}">14-day spend</text>')
    sy0, sy1 = pan_y + 64, pan_y + 140
    s.append(f'<line x1="{ix0}" y1="{sy1 + 0.5}" x2="{ix1}" y2="{sy1 + 0.5}" stroke="{t["grid"]}" stroke-width="1.5"/>')
    vmax = 11.6
    for data, col in ((SPARK_CODEX, "blue"), (SPARK_CLAUDE, "clay")):
        d, end = spark_path(None, data, ix0, ix1 - 6, sy0, sy1 - 4, vmax)
        s.append(f'<path d="{d}" fill="none" stroke="{t[col]}" stroke-width="3" '
                 'stroke-linecap="round" stroke-linejoin="round"/>')
        s.append(f'<circle cx="{end[0]:.1f}" cy="{end[1]:.1f}" r="5" fill="{t[col]}" '
                 f'stroke="{t["panel"]}" stroke-width="2"/>')
    # Limit meters: one pair per window, Claude on top, Codex below.
    bx = ix0 + 64
    rows = [("5h", pan_y + 182, (0.62, 0.34)), ("week", pan_y + 236, (0.44, 0.22))]
    for label, y, (fc, fx) in rows:
        s.append(f'<text class="mono small mu" x="{ix0}" y="{y + 17}">{label}</text>')
        s += bar(t, bx, y, ix1 - bx, 8, fc, "clay")
        s += bar(t, bx, y + 16, ix1 - bx, 8, fx, "blue")
    s.append("</svg>")
    return "\n".join(s) + "\n"


def sources(t):
    """Where each number comes from: local logs for tokens and cost, two endpoints for limits."""
    W, H = 1280, 628
    s = svg_open(W, H, "Where the numbers come from. Tokens and cost: read from the local logs, "
                       "~/.claude/projects/ for Claude Code and ~/.codex/ for Codex, deduplicated and "
                       "priced per API response, shown per model and range. Claude limits: "
                       "the token from the Keychain item Claude Code-credentials, sent to Anthropic's "
                       "/api/oauth/usage; on a 401 the token is refreshed and written back. Codex limits: "
                       "the token from ~/.codex/auth.json, sent to ChatGPT's /wham/usage; read-only.")
    s.append(base_style(t))
    s.append(card(W, H, t))
    ax, aw = 72, 372
    bx, bw = 540, 300
    cx, cw = 924, 284
    h = 88
    # Lane 1: both logs -> tokens and cost
    a1, a2 = 56, 164
    c1 = (a1 + a2 + h) / 2 - h / 2
    s += connectors(t, [curve(ax + aw, a1 + h / 2, bx, c1 + h / 2),
                        curve(ax + aw, a2 + h / 2, bx, c1 + h / 2),
                        f"M{bx + bw} {c1 + h / 2} H{cx}"])
    s += mono_node(t, ax, a1, aw, h, "Claude Code logs", "~/.claude/projects/", dot="clay")
    s += mono_node(t, ax, a2, aw, h, "Codex rollouts", "~/.codex/", dot="blue")
    s += mono_node(t, bx, c1, bw, h, "Dedup and price", "per API response", dot=None)
    s += mono_node(t, cx, c1, cw, h, "Tokens and cost", "per model · range", dot=None)
    # Lane 2: Claude limits
    y2 = 300
    s += connectors(t, [f"M{ax + aw} {y2 + h / 2} H{bx}", f"M{bx + bw} {y2 + h / 2} H{cx}"])
    s += mono_node(t, ax, y2, aw, h, "Claude Code token", "Claude Code-credentials", dot="clay")
    s += mono_node(t, bx, y2, bw, h, "Anthropic", "/api/oauth/usage", dot=None)
    s += mono_node(t, cx, y2, cw, h, "Claude limits", "5h · weekly", dot="clay")
    s.append(f'<text class="mono cap clay" x="{bx + 2}" y="{y2 + h + 34}">401 → refresh, write back</text>')
    # Lane 3: Codex limits
    y3 = 468
    s += connectors(t, [f"M{ax + aw} {y3 + h / 2} H{bx}", f"M{bx + bw} {y3 + h / 2} H{cx}"])
    s += mono_node(t, ax, y3, aw, h, "ChatGPT token", "~/.codex/auth.json", dot="blue")
    s += mono_node(t, bx, y3, bw, h, "ChatGPT", "/wham/usage", dot=None)
    s += mono_node(t, cx, y3, cw, h, "Codex limits", "5h · weekly", dot="blue")
    s.append(f'<text class="mono cap blue" x="{bx + 2}" y="{y3 + h + 34}">read-only</text>')
    s.append("</svg>")
    return "\n".join(s) + "\n"


def sync(t):
    """Optional cloud sync: one Mac uploads ciphertext; other devices read it."""
    W, H = 1280, 420
    s = svg_open(W, H, "Cloud sync: the main Mac uploads an AES-256-GCM encrypted snapshot to a "
                       "Supabase project you own, which stores ciphertext only. Other Macs, the phone "
                       "web app and the iPhone app download and decrypt it. The key never leaves your devices.")
    s.append(base_style(t))
    s.append(card(W, H, t))
    cy = 180
    mx, mw = 72, 248
    sx, sw = 528, 260
    vx, vw, vh = 904, 304, 60
    h = 100
    vys = [cy - 92, cy, cy + 92]
    s += connectors(t, [f"M{mx + mw} {cy} H{sx}"] + [curve(sx + sw, cy, vx, y) for y in vys])
    s += node(t, mx, cy - h / 2, mw, h, "Main Mac", "This Mac uploads", dot="clay")
    s.append(f'<text class="mono cap clay" x="{(mx + mw + sx) / 2}" y="{cy - 18}" text-anchor="middle">AES-256-GCM</text>')
    s += node(t, sx, cy - h / 2, sw, h, "Supabase", "ciphertext only", dot=None)
    for y, lab in zip(vys, ["Other Macs", "Phone web app", "iPhone app"]):
        s += node(t, vx, y - vh / 2, vw, vh, lab, dot="sage", rx=12)
    s.append(f'<text class="sans cap mu" x="{W / 2}" y="{H - 48}" text-anchor="middle">'
             'The key never leaves your devices. The server only stores ciphertext.</text>')
    s.append("</svg>")
    return "\n".join(s) + "\n"


BUILDERS = {"hero": hero, "sources": sources, "sync": sync}

if __name__ == "__main__":
    sys.exit(write_all(BUILDERS))
