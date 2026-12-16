#!/usr/bin/env python3
# SPDX-License-Identifier: LGPL-2.1-or-later
"""Renders the progress graphic of Readme.md (light and dark SVG).

Every number below is a measured value from docs/measurements.md; the
comment next to it names the measurement. Usage:

    python3 scripts/progress-graphic.py            # writes docs/img/progress-{light,dark}.svg
"""

from decimal import ROUND_HALF_UP, Decimal
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
OUT = ROOT / "docs" / "img"

AS_OF = "2026-12-16"

# End-to-end speed-up against the FFmpeg CLI (2 passes, source codec, 120 s
# excerpts), median wall time ratio per milestone. From M10 on, several audio
# tracks run one after the other (D13: less CPU time, more wall time).
MILESTONES = [
    ("M5", "baseline"),               # FFmpeg's loudnorm via libavfilter in FastLoud
    ("M7", "NEON\nengine"),        # NEON, prefix cache, thread pipeline
    ("M8", "meter +\nreplay"),
    ("M9", "fewer\ncopies"),
    ("M11", "deferred\nwindows"),     # A1b, running 400 ms chains, D15
    ("M12", "limiter\nSIMD"),         # gain ramp, peak prefilter, clamp vectorized
    ("M14", "resampler\nsplit"),      # up-resampler on two threads (M13, D16), final state
]
SERIES = [
    # name, detail, factors per milestone
    ("testmovie1", "1 track 5.1", [25.2 / 25.6, 24.57 / 3.57, 24.48 / 2.31, 25.90 / 2.255, 25.165 / 1.855,
                                   24.46 / 1.41, 24.356 / 1.329]),
    ("testmovie2", "2 tracks 5.1", [26.7 / 26.6, 26.02 / 4.70, 26.16 / 3.78, 28.34 / 3.259, 27.168 / 3.231,
                                    26.17 / 2.76, 26.207 / 2.629]),
    ("testmovie3", "2 tracks 5.1", [27.7 / 27.3, 26.50 / 4.74, 26.01 / 3.78, 26.05 / 3.485, 26.898 / 3.389,
                                    27.00 / 3.22, 26.169 / 2.738]),
]
# M14 wall time (s), FFmpeg CLI vs FastLoud; TrueHD and DTS are written as AC3 (D17)
WALL = [
    ("testmovie1", "1× AC3 5.1", 24.356, 1.329),
    ("testmovie2", "2× AC3 5.1", 26.207, 2.629),
    ("testmovie3", "2× AC3 5.1", 26.169, 2.738),
    ("testmovie4", "2× TrueHD 7.1 + 2× AC3 5.1", 42.200, 9.919),
    ("testmovie5", "2× DTS-HD MA 5.1", 25.776, 3.741),
]
# M14 CPU time, FFmpeg CLI / FastLoud: 25.54/5.25, 55.42/10.49, 55.28/10.83, 173.50/32.95, 55.03/13.19
CPU_LESS = "4.2–5.3×"
# Readme §10 development order: status done / active / next / open
STAGES = [
    ("Base program", "done"),
    ("Tests & bench", "done"),
    ("Bottlenecks", "done"),
    ("Bit-identical engine", "done"),
    ("Memory & CPU", "active"),
    ("SIMD & threads", "active"),
    ("GPU (evaluated)", "done"),   # D14: measured, not in the default path
    ("Backend selection", "next"),
    ("End to end", "open"),
    ("Builds & docs", "open"),
]

THEMES = {
    "light": dict(
        bg="#ffffff", border="#d0d7de", tile="#f6f8fa", ink="#1f2328", ink2="#59636e",
        muted="#818b98", grid="#e6e8eb", axis="#c2c8cf", ffmpeg="#8c959f",
        s=["#257de0", "#f47230", "#00a37f"], good="#1a7f37", good_bg="#dafbe1",
        act="#0969da", act_bg="#ddf4ff", next_bg="#fff8c5", next="#9a6700",
    ),
    "dark": dict(
        bg="#0d1117", border="#30363d", tile="#161b22", ink="#e6edf3", ink2="#9198a1",
        muted="#7d8590", grid="#21262d", axis="#3d444d", ffmpeg="#6e7681",
        s=["#4f9cf0", "#f0884f", "#2ac29a"], good="#3fb950", good_bg="#12261e",
        act="#4493f8", act_bg="#121d2f", next_bg="#272115", next="#d29922",
    ),
}

FONT = "-apple-system,BlinkMacSystemFont,'Segoe UI','Noto Sans',Helvetica,Arial,sans-serif"
W, H = 960, 712


def esc(s):
    return s.replace("&", "&amp;").replace("<", "&lt;").replace(">", "&gt;")


def fmt(x, nd=1):
    # round half up on the decimal digits, as in docs/measurements.md
    q = Decimal(1).scaleb(-nd)
    return str(Decimal(repr(round(x, 10))).quantize(q, rounding=ROUND_HALF_UP))


def render(t):
    o = []
    a = o.append
    a(f'<svg xmlns="http://www.w3.org/2000/svg" width="{W}" height="{H}" viewBox="0 0 {W} {H}" '
      f'role="img" aria-labelledby="t d" font-family="{FONT}">')
    best = max(ff / fl for _, _, ff, fl in WALL)
    lo = min(ff / fl for _, _, ff, fl in WALL)
    a('<title id="t">FastLoud vs. FFmpeg loudnorm: progress</title>')
    a(f'<desc id="d">End to end {fmt(lo)} to {fmt(best)} times faster than the FFmpeg CLI with '
      f'bit-identical output; speed-up per milestone M5 to M14 and development stages.</desc>')
    a(f'<rect x="0.5" y="0.5" width="{W-1}" height="{H-1}" rx="16" fill="{t["bg"]}" stroke="{t["border"]}"/>')

    # header
    a(f'<text x="32" y="50" font-size="24" font-weight="600" fill="{t["ink"]}">FastLoud vs. FFmpeg loudnorm</text>')
    a(f'<text x="32" y="74" font-size="13" fill="{t["ink2"]}">Progress as of {AS_OF} · Apple M1 · '
      f'120 s excerpts of five films · 2 passes incl. re-encode · same output, bit for bit</text>')

    # KPI tiles
    tiles = [
        (f"{fmt(lo)}–{fmt(best)}×", "faster end to end than the FFmpeg CLI"),
        (CPU_LESS, "less CPU time than the FFmpeg CLI"),
        (None, "5 full films · 15 clip checks · 141 edge cases"),
    ]
    tw = (W - 64 - 32) / 3
    for i, (val, lab) in enumerate(tiles):
        x = 32 + i * (tw + 16)
        a(f'<rect x="{x:.1f}" y="96" width="{tw:.1f}" height="84" rx="10" fill="{t["tile"]}"/>')
        if val is None:
            cx, cy = x + 34, 133
            a(f'<circle cx="{cx:.1f}" cy="{cy}" r="13" fill="{t["good"]}"/>')
            a(f'<path d="M{cx-6:.1f} {cy+0.5} l4.2 4.2 l8 -8.6" fill="none" stroke="{t["bg"]}" '
              f'stroke-width="2.6" stroke-linecap="round" stroke-linejoin="round"/>')
            a(f'<text x="{x+56:.1f}" y="143" font-size="28" font-weight="600" fill="{t["good"]}">bit-identical</text>')
        else:
            a(f'<text x="{x+22:.1f}" y="143" font-size="30" font-weight="600" fill="{t["ink"]}">{esc(val)}</text>')
        a(f'<text x="{x+22:.1f}" y="166" font-size="13" fill="{t["ink2"]}">{esc(lab)}</text>')

    # --- left: speed-up per milestone
    px0, px1, py0, py1 = 78, 396, 238, 478
    a(f'<text x="32" y="216" font-size="15" font-weight="600" fill="{t["ink"]}">Speed-up vs. FFmpeg CLI by milestone</text>')
    ymax = 20.0
    def Y(v):
        return py1 - (v / ymax) * (py1 - py0)
    def X(i):
        return px0 + i * (px1 - px0) / (len(MILESTONES) - 1)
    for g in (0, 5, 10, 15, 20):
        y = Y(g)
        a(f'<line x1="{px0-8}" x2="{px1+8}" y1="{y:.1f}" y2="{y:.1f}" stroke="{t["grid"] if g else t["axis"]}" stroke-width="1"/>')
        a(f'<text x="{px0-16}" y="{y+4:.1f}" font-size="12" text-anchor="end" fill="{t["muted"]}">{g}×</text>')
    # FFmpeg reference line at 1x
    y1x = Y(1)
    a(f'<line x1="{px0-8}" x2="{px1+8}" y1="{y1x:.1f}" y2="{y1x:.1f}" stroke="{t["ffmpeg"]}" stroke-width="1.5" stroke-dasharray="6 4"/>')
    a(f'<text x="{px0+30}" y="{y1x-7:.1f}" font-size="11" fill="{t["ink2"]}">FFmpeg CLI = 1×</text>')
    for i, (m, sub) in enumerate(MILESTONES):
        x = X(i)
        a(f'<text x="{x:.1f}" y="{py1+22}" font-size="12" font-weight="600" text-anchor="middle" fill="{t["ink2"]}">{m}</text>')
        for j, ln in enumerate(sub.split("\n")):
            a(f'<text x="{x:.1f}" y="{py1+38+j*13}" font-size="11" text-anchor="middle" fill="{t["muted"]}">{esc(ln)}</text>')
    dashes = ["", ' stroke-dasharray="2 4"', ' stroke-dasharray="10 5"']
    markers = ["circle", "triangle", "square"]
    for k, (name, detail, vals) in enumerate(SERIES):
        col = t["s"][k]
        pts = " ".join(f"{X(i):.1f},{Y(v):.1f}" for i, v in enumerate(vals))
        a(f'<polyline points="{pts}" fill="none" stroke="{col}" stroke-width="2.5" '
          f'stroke-linejoin="round" stroke-linecap="round"{dashes[k]}/>')
        for i, v in enumerate(vals):
            x, y = X(i), Y(v)
            if markers[k] == "circle":
                a(f'<circle cx="{x:.1f}" cy="{y:.1f}" r="5" fill="{col}" stroke="{t["bg"]}" stroke-width="2"/>')
            elif markers[k] == "triangle":
                a(f'<path d="M{x:.1f} {y-6:.1f} L{x+6:.1f} {y+4.5:.1f} L{x-6:.1f} {y+4.5:.1f} Z" fill="{col}" stroke="{t["bg"]}" stroke-width="2" stroke-linejoin="round"/>')
            else:
                a(f'<rect x="{x-5:.1f}" y="{y-5:.1f}" width="10" height="10" rx="1.5" fill="{col}" stroke="{t["bg"]}" stroke-width="2"/>')
    # end labels, spread apart if close
    ends = sorted(((Y(s[2][-1]), k) for k, s in enumerate(SERIES)))
    placed = []
    for y, k in ends:
        if placed and y - placed[-1][0] < 40:
            y = placed[-1][0] + 40
        placed.append((y, k))
    for y, k in placed:
        name, detail, vals = SERIES[k]
        a(f'<text x="{px1+18}" y="{y+1:.1f}" font-size="16" font-weight="600" fill="{t["ink"]}">{fmt(vals[-1])}×</text>')
        a(f'<text x="{px1+18}" y="{y+16:.1f}" font-size="11" fill="{t["ink2"]}">{name} · {esc(detail)}</text>')

    # --- right: wall time per excerpt
    rx0 = 560
    a(f'<text x="{rx0}" y="216" font-size="15" font-weight="600" fill="{t["ink"]}">Wall time per 120 s excerpt (M14)</text>')
    bx0, bw = rx0 + 4, 280.0
    smax = 45.0
    for i, (name, detail, ff, fl) in enumerate(WALL):
        gy = 244 + i * 58
        a(f'<text x="{bx0}" y="{gy}" font-size="12" fill="{t["ink2"]}"><tspan font-weight="600" fill="{t["ink"]}">{name}</tspan> · {esc(detail)}</text>')
        w1 = ff / smax * bw
        w2 = max(fl / smax * bw, 4)
        a(f'<rect x="{bx0}" y="{gy+8}" width="{w1:.1f}" height="14" rx="4" fill="{t["ffmpeg"]}"/>')
        a(f'<text x="{bx0+w1+8:.1f}" y="{gy+20}" font-size="12" fill="{t["ink2"]}">{fmt(ff)} s</text>')
        a(f'<rect x="{bx0}" y="{gy+26}" width="{w2:.1f}" height="14" rx="4" fill="{t["s"][0]}"/>')
        a(f'<text x="{bx0+w2+8:.1f}" y="{gy+38}" font-size="12" fill="{t["ink"]}">'
          f'<tspan font-weight="600">{fmt(fl, 2)} s</tspan><tspan dx="9" fill="{t["ink2"]}">·</tspan><tspan dx="9" fill="{t["ink2"]}">{fmt(ff/fl)}× faster</tspan></text>')
    ly = 548
    a(f'<rect x="{bx0}" y="{ly-9}" width="10" height="10" rx="2" fill="{t["ffmpeg"]}"/>')
    a(f'<text x="{bx0+16}" y="{ly}" font-size="12" fill="{t["ink2"]}">FFmpeg CLI (loudnorm)</text>')
    a(f'<rect x="{bx0+170}" y="{ly-9}" width="10" height="10" rx="2" fill="{t["s"][0]}"/>')
    a(f'<text x="{bx0+186}" y="{ly}" font-size="12" fill="{t["ink2"]}">FastLoud</text>')

    # --- stages
    sy = 594
    a(f'<text x="32" y="{sy}" font-size="15" font-weight="600" fill="{t["ink"]}">Development order (Readme §10)</text>')
    leg = [("done", "done"), ("active", "in progress"), ("next", "next up"), ("open", "open")]
    lx = W - 32
    for key, lab in reversed(leg):
        tw_ = 6.4 * len(lab) + 22
        lx -= tw_
        draw_dot(a, t, key, lx + 6, sy - 5, 5)
        a(f'<text x="{lx+16:.1f}" y="{sy}" font-size="12" fill="{t["ink2"]}">{lab}</text>')
        lx -= 10
    n = len(STAGES)
    gap = 8
    pw = (W - 64 - gap * (n - 1)) / n
    for i, (name, st) in enumerate(STAGES):
        x = 32 + i * (pw + gap)
        y = sy + 16
        fill, stroke, ink = {
            "done": (t["good_bg"], t["good"], t["ink"]),
            "active": (t["act_bg"], t["act"], t["ink"]),
            "next": (t["next_bg"], t["next"], t["ink"]),
            "open": (t["bg"], t["border"], t["ink2"]),
        }[st]
        dash = ' stroke-dasharray="4 3"' if st == "open" else ""
        a(f'<rect x="{x:.1f}" y="{y}" width="{pw:.1f}" height="58" rx="8" fill="{fill}" stroke="{stroke}" stroke-width="1"{dash}/>')
        draw_dot(a, t, st, x + 14, y + 16, 6)
        a(f'<text x="{x+26:.1f}" y="{y+21}" font-size="13" font-weight="600" fill="{ink}">{i+1}</text>')
        words = name.split(" ")
        lines, cur = [], ""
        for w_ in words:
            cand = (cur + " " + w_).strip()
            if len(cand) > 11 and cur:
                lines.append(cur)
                cur = w_
            else:
                cur = cand
        lines.append(cur)
        for j, ln in enumerate(lines[:2]):
            a(f'<text x="{x+9:.1f}" y="{y+38+j*13}" font-size="11" fill="{ink}">{esc(ln)}</text>')

    a(f'<text x="32" y="{H-14}" font-size="11" fill="{t["muted"]}">Medians of 3 runs after 1 warm-up; Apple M1 (4P+4E), FFmpeg 9.0.2; '
      f'tracks one after the other from M10. Raw data and method: docs/measurements.md (M5–M14).</text>')
    a("</svg>")
    return "\n".join(o) + "\n"


def draw_dot(a, t, st, cx, cy, r):
    if st == "done":
        a(f'<circle cx="{cx:.1f}" cy="{cy:.1f}" r="{r}" fill="{t["good"]}"/>')
        a(f'<path d="M{cx-r*0.5:.1f} {cy:.1f} l{r*0.35:.1f} {r*0.35:.1f} l{r*0.65:.1f} {-r*0.7:.1f}" fill="none" '
          f'stroke="{t["bg"]}" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round"/>')
    elif st == "active":
        a(f'<circle cx="{cx:.1f}" cy="{cy:.1f}" r="{r}" fill="none" stroke="{t["act"]}" stroke-width="1.6"/>')
        a(f'<path d="M{cx:.1f} {cy-r:.1f} A{r} {r} 0 0 1 {cx:.1f} {cy+r:.1f} Z" fill="{t["act"]}"/>')
    elif st == "next":
        a(f'<circle cx="{cx:.1f}" cy="{cy:.1f}" r="{r}" fill="none" stroke="{t["next"]}" stroke-width="1.6"/>')
        a(f'<circle cx="{cx:.1f}" cy="{cy:.1f}" r="{r*0.4:.1f}" fill="{t["next"]}"/>')
    else:
        a(f'<circle cx="{cx:.1f}" cy="{cy:.1f}" r="{r}" fill="none" stroke="{t["muted"]}" stroke-width="1.4" stroke-dasharray="2 2"/>')


def main():
    OUT.mkdir(parents=True, exist_ok=True)
    for name, t in THEMES.items():
        p = OUT / f"progress-{name}.svg"
        p.write_text(render(t), encoding="utf-8")
        print(p.relative_to(ROOT))


if __name__ == "__main__":
    main()
