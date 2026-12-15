#!/usr/bin/env python3
# SPDX-License-Identifier: LGPL-2.1-or-later
"""bench — benchmark harness: FastLoud variants against each other and
against the ffmpeg CLI, with a persistent history.

For every input it runs `fastloud benchmark --json` once per variant (each
variant is a fastloud binary, e.g. two builds of different commits), and
with --ffmpeg the comparable ffmpeg CLI commands:

  ffmpeg decode        -t S -i IN -map 0:a:N -f null -
  ffmpeg decode+chain  -t S -i IN -map 0:a:N -af loudnorm=... -ar RATE -f null -
                       (compare with fastloud decode + chain)
  ffmpeg e2e           pass 1 (-f null, stats) + pass 2 (all streams, mkv/mp4),
                       the same recipe as scripts/ffref.py (with --e2e)

External commands are timed per run with wait4() (wall, user+sys CPU, peak
RSS). Results go to work/bench/<stamp>[-label]/results.json; one line per
(input, variant, stage) is appended to work/bench/history.jsonl together with
git revision, binary hash, host and load average, so later runs can be
compared with `--history`.

Usage:
  scripts/bench.py INPUT... [--variant NAME=BIN]... [--ffmpeg] [--e2e]
                   [--seconds 120] [--repeat 3] [--warmup 1] [--stages engine]
                   [--lufs -16 --lra 11 --tp -1.5] [--label TEXT]
  scripts/bench.py --history [--last 20]
Measurements are only meaningful on an otherwise idle machine: the script
warns when the 1-minute load average exceeds --max-load.
"""

import argparse
import hashlib
import json
import os
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import ffref  # noqa: E402  (shared ffmpeg recipe helpers)

ROOT = Path(__file__).resolve().parent.parent
BENCH = ROOT / "work" / "bench"
HISTORY = BENCH / "history.jsonl"


def timed(cmd):
    """Runs cmd; returns dict(wall, user, sys, rss, rc, stdout, stderr)."""
    with tempfile.TemporaryFile() as out, tempfile.TemporaryFile() as err:
        t0 = time.monotonic()
        p = subprocess.Popen([str(c) for c in cmd], stdin=subprocess.DEVNULL, stdout=out, stderr=err)
        _, status, ru = os.wait4(p.pid, 0)
        wall = time.monotonic() - t0
        p.returncode = os.waitstatus_to_exitcode(status)
        out.seek(0)
        err.seek(0)
        rss = ru.ru_maxrss if sys.platform == "darwin" else ru.ru_maxrss * 1024
        return dict(wall=wall, user=ru.ru_utime, sys=ru.ru_stime, rss=rss, rc=p.returncode,
                    stdout=out.read().decode(errors="replace"), stderr=err.read().decode(errors="replace"))


def must(r, cmd):
    if r["rc"] != 0:
        sys.exit(f"command failed ({r['rc']}): {' '.join(map(str, cmd))}\n{r['stderr'][-3000:]}")
    return r


def summarize(stage, detail, audio_seconds, runs):
    walls = sorted(r["wall"] for r in runs)
    med = statistics.median(walls)
    cores = statistics.median([(r["user"] + r["sys"]) / r["wall"] if r["wall"] else 0 for r in runs])
    res = dict(stage=stage, detail=detail, audio_seconds=audio_seconds, median_wall=med,
               min_wall=walls[0], max_wall=walls[-1], realtime=audio_seconds / med if med else 0,
               cpu_cores=cores, runs=[{k: r[k] for k in ("wall", "user", "sys", "rss") if k in r} for r in runs])
    if any("rss" in r for r in runs):
        res["peak_rss_bytes"] = max(r.get("rss", 0) for r in runs)
    return res


def repeat(cmd, warmup, n, check=None):
    runs = []
    for i in range(warmup + n):
        r = must(timed(cmd), cmd)
        if check:
            check(r)
        if i >= warmup:
            runs.append(r)
    return runs


def git_info():
    def g(*a):
        p = subprocess.run(["git", "-C", str(ROOT), *a], capture_output=True, text=True)
        return p.stdout.strip() if p.returncode == 0 else None
    return dict(rev=g("rev-parse", "--short", "HEAD"), dirty=bool(g("status", "--porcelain", "--untracked-files=no")))


def file_sha(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for b in iter(lambda: f.read(1 << 20), b""):
            h.update(b)
    return h.hexdigest()[:12]


def ln_args(a):
    return ["--lufs", ffref.fmt(a.lufs), "--lra", ffref.fmt(a.lra), "--true-peak", ffref.fmt(a.tp)]


# ------------------------------------------------------------------ ffmpeg ---

def audio_plans(inp, sel):
    """Audio streams of `inp` and FastLoud's output rule (D17) for the selected ones, as in ffref.py."""
    probe = ffref.ffprobe_json(inp, "-show_streams")
    audio = [s for s in probe["streams"] if s["codec_type"] == "audio"]
    for idx, lay in ffref.guessed_layouts(inp).items():
        for s in audio:
            if s["index"] == idx and not s.get("channel_layout"):
                s["channel_layout"] = lay
    plans = {n: ffref.output_plan(audio[n], None, None) for n in sel}
    pre = {n: f"aresample=ochl={plans[n][2]}," if plans[n][2] else "" for n in sel}
    return audio, plans, pre


def ffmpeg_engine(a, inp, audio_n, rate, seconds):
    res = []
    _, _, pre = audio_plans(inp, [audio_n])
    base = [a.ffmpeg_bin, "-nostdin", "-hide_banner", "-v", "error"]
    lim = ["-t", ffref.fmt(seconds)] if seconds else []
    cmd = base + lim + ["-i", inp, "-map", f"0:a:{audio_n}", "-f", "null", "-"]
    res.append(summarize("decode", "ffmpeg " + " ".join(map(str, cmd[4:])), seconds,
                         repeat(cmd, a.warmup, a.repeat)))
    cmd = base + lim + ["-i", inp, "-map", f"0:a:{audio_n}", "-af", pre[audio_n] + ffref.loudnorm(a.lufs, a.lra, a.tp),
                        "-ar", str(rate), "-f", "null", "-"]
    res.append(summarize("decode+chain", "ffmpeg " + " ".join(map(str, cmd[4:])), seconds,
                         repeat(cmd, a.warmup, a.repeat)))
    return res


def ffmpeg_e2e(a, inp, duration):
    """Two-pass (or one-pass) ffmpeg recipe of scripts/ffref.py, output deleted."""
    probe = ffref.ffprobe_json(inp, "-show_streams")
    n_audio = sum(1 for s in probe["streams"] if s["codec_type"] == "audio")
    sel = list(range(n_audio)) if a.audio == "all" else [int(x) for x in a.audio.split(",")]
    audio, plans, pre = audio_plans(inp, sel)
    runs = []
    with tempfile.TemporaryDirectory(dir=BENCH) as td:
        td = Path(td)
        for i in range(a.warmup + a.repeat):
            measured, parts = {}, []
            if a.passes == 2:
                cmd = [a.ffmpeg_bin, "-nostdin", "-hide_banner", "-v", "error", "-y", "-i", inp]
                for n in sel:
                    cmd += ["-map", f"0:a:{n}", "-af",
                            pre[n] + ffref.loudnorm(a.lufs, a.lra, a.tp,
                                                    extra=f":print_format=json:stats_file={td}/p1-a{n}.json"),
                            "-f", "null", "-"]
                parts.append(must(timed(cmd), cmd))
                for n in sel:
                    measured[n] = json.loads((td / f"p1-a{n}.json").read_text())
            out = td / f"out{Path(inp).suffix}"
            cmd = [a.ffmpeg_bin, "-nostdin", "-hide_banner", "-v", "error", "-y", "-i", inp, "-map", "0", "-c", "copy"]
            for n in sel:
                s = audio[n]
                m = measured.get(n)
                filt = pre[n] + ffref.loudnorm(a.lufs, a.lra, a.tp, m if m and ffref.finite(m) else None)
                enc, br, _, rate = plans[n]
                cmd += [f"-c:a:{n}", enc, f"-ar:a:{n}", rate, f"-filter:a:{n}", filt]
                if br:
                    cmd += [f"-b:a:{n}", br]
            cmd += [str(out)]
            parts.append(must(timed(cmd), cmd))
            out.unlink(missing_ok=True)
            if i >= a.warmup:
                runs.append(dict(wall=sum(p["wall"] for p in parts), user=sum(p["user"] for p in parts),
                                 sys=sum(p["sys"] for p in parts), rss=max(p["rss"] for p in parts),
                                 passes=[p["wall"] for p in parts]))
    r = summarize("e2e", f"ffmpeg {a.passes}-pass recipe of ffref.py, audio {a.audio}", duration, runs)
    r["runs"] = [dict(x, passes=y["passes"]) for x, y in zip(r["runs"], runs)]
    return r


# ---------------------------------------------------------------- printing ---

def print_table(inp, columns):
    """columns: list of (name, {stage: result})"""
    stages = []
    for _, res in columns:
        for s in res:
            if s not in stages:
                stages.append(s)
    w = max(12, *(len(n) for n, _ in columns))
    print(f"\n{inp}")
    print(f"  {'stage':<13}" + "".join(f"{n:>{w + 12}}" for n, _ in columns))
    for st in stages:
        cells = []
        base = None
        for _, res in columns:
            r = res.get(st)
            if not r:
                cells.append(f"{'-':>{w + 12}}")
                continue
            if base is None:
                base = r["median_wall"]
                rel = ""
            else:
                rel = f" ({base / r['median_wall']:.2f}x)" if r["median_wall"] else ""
            cells.append(f"{r['median_wall']:>{w - 1}.3f}s{rel:>12}")
        print(f"  {st:<13}" + "".join(cells))
    print("  (median wall seconds; factor = first column / this column, >1 = faster)")


def show_history(a):
    if not HISTORY.exists():
        sys.exit("no history yet")
    rows = [json.loads(l) for l in HISTORY.read_text().splitlines() if l.strip()]
    for r in rows[-a.last:]:
        print(f"{r['time']}  {r.get('label') or '-':<14} {r['variant']:<12} {r.get('git', {}).get('rev') or '-':<8}"
              f"{'*' if r.get('git', {}).get('dirty') else ' '} {Path(r['input']).name[:28]:<28} {r['stage']:<13}"
              f" {r['median_wall']:9.3f}s {r['realtime']:8.1f}x  load {r['load'][0]:.2f}")


# -------------------------------------------------------------------- main ---

def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("inputs", nargs="*", type=Path)
    ap.add_argument("--variant", action="append", default=[],
                    help="NAME=PATH[@BACKEND] of a fastloud binary, optionally with its --backend "
                         "(reference|native|native-cref|auto); repeatable; default current=target/release/fastloud")
    ap.add_argument("--ffmpeg", action="store_true", help="also time the ffmpeg CLI")
    ap.add_argument("--ffmpeg-bin", default="ffmpeg")
    ap.add_argument("--e2e", action="store_true", help="also time the complete pipeline (whole file)")
    ap.add_argument("--stages", default="engine")
    ap.add_argument("--seconds", type=float, default=120.0)
    ap.add_argument("--repeat", type=int, default=3)
    ap.add_argument("--warmup", type=int, default=1)
    ap.add_argument("--passes", type=int, default=2, choices=(1, 2))
    ap.add_argument("--audio", default="all")
    ap.add_argument("--lufs", type=float, default=-24.0)
    ap.add_argument("--lra", type=float, default=7.0)
    ap.add_argument("--tp", type=float, default=-2.0)
    ap.add_argument("--label", default="")
    ap.add_argument("--max-load", type=float, default=1.5)
    ap.add_argument("--history", action="store_true", help="print the stored history and exit")
    ap.add_argument("--last", type=int, default=30)
    a = ap.parse_args()
    if a.history:
        return show_history(a)
    if not a.inputs:
        ap.error("no input")

    variants = []
    for v in a.variant or [f"current={ROOT / 'target' / 'release' / 'fastloud'}"]:
        name, _, path = v.partition("=")
        if not path:
            name, path = Path(v).parent.parent.name or "fastloud", v
        backend = None
        head, at, tail = path.rpartition("@")
        if at and tail in ("reference", "native", "native-cref", "auto"):
            path, backend = head, tail
        if not Path(path).exists():
            sys.exit(f"{path} not found")
        variants.append((name, Path(path).resolve(), backend))

    load = os.getloadavg()
    if load[0] > a.max_load:
        print(f"WARNING: load average {load[0]:.2f} > {a.max_load}: other work competes for the CPU, "
              f"numbers will be noisy", file=sys.stderr)
    BENCH.mkdir(parents=True, exist_ok=True)
    stamp = time.strftime("%Y%m%d-%H%M%S")
    out_dir = BENCH / (stamp + (f"-{a.label}" if a.label else ""))
    out_dir.mkdir()
    git = git_info()
    stages = a.stages + (",e2e" if a.e2e else "")
    all_results = dict(time=stamp, label=a.label, git=git, load_start=load, args=vars(a) | {"inputs": [str(i) for i in a.inputs]},
                       inputs=[])

    for inp in a.inputs:
        inp = str(inp)
        entry = dict(input=inp, variants={}, ffmpeg=None)
        columns = []
        first_report = None
        for name, binpath, backend in variants:
            print(f"[{name}] {inp} ...", file=sys.stderr, flush=True)
            cmd = [binpath, "-q", "benchmark", inp, "--json", "--stages", stages, "--seconds", ffref.fmt(a.seconds),
                   "--repeat", str(a.repeat), "--warmup", str(a.warmup), "--passes", str(a.passes),
                   "--audio", a.audio, "--out-dir", out_dir, *ln_args(a)]
            if backend:
                cmd += ["--backend", backend]
            r = must(timed(cmd), cmd)
            rep = json.loads(r["stdout"])
            rep["binary"] = dict(path=str(binpath), sha256=file_sha(binpath))
            rep["process_peak_rss_bytes"] = r["rss"]
            entry["variants"][name] = rep
            first_report = first_report or rep
            by = {s["stage"]: s for s in rep["results"]}
            if "decode" in by and "chain" in by:
                d, c = by["decode"], by["chain"]
                by["decode+chain"] = dict(stage="decode+chain", median_wall=d["median_wall"] + c["median_wall"],
                                          realtime=c["audio_seconds"] / (d["median_wall"] + c["median_wall"]),
                                          audio_seconds=c["audio_seconds"])
            columns.append((name, by))
            for s in rep.get("skipped", []):
                print(f"  [{name}] {s['stage']} skipped: {s['reason']}", file=sys.stderr)
        if a.ffmpeg:
            print(f"[ffmpeg] {inp} ...", file=sys.stderr, flush=True)
            secs = first_report["audio_seconds"]
            rate = int(first_report["stream"].split("@")[1].split()[0])
            res = ffmpeg_engine(a, inp, first_report["audio_index"], rate, secs if a.seconds > 0 else None)
            if a.e2e:
                dur = next((s["audio_seconds"] for s in first_report["results"] if s["stage"] == "e2e"), 0.0)
                res.append(ffmpeg_e2e(a, inp, dur))
            entry["ffmpeg"] = res
            columns.append(("ffmpeg", {s["stage"]: s for s in res}))
        all_results["inputs"].append(entry)
        print_table(inp, columns)

        with HISTORY.open("a") as h:
            for name, by in columns:
                for st, r in by.items():
                    if "runs" not in r:
                        continue
                    binary = entry["variants"].get(name, {}).get("binary") if name != "ffmpeg" else {"path": a.ffmpeg_bin}
                    h.write(json.dumps(dict(time=stamp, label=a.label, variant=name, input=inp, stage=st,
                                            median_wall=r["median_wall"], min_wall=r["min_wall"], max_wall=r["max_wall"],
                                            realtime=r["realtime"], cpu_cores=r["cpu_cores"],
                                            audio_seconds=r["audio_seconds"], repeat=a.repeat, git=git, binary=binary,
                                            params=dict(I=a.lufs, LRA=a.lra, TP=a.tp), load=load,
                                            host=first_report["host"]["cpu"])) + "\n")

    (out_dir / "results.json").write_text(json.dumps(all_results, indent=2))
    end_load = os.getloadavg()
    print(f"\nresults: {out_dir / 'results.json'}   load start {load[0]:.2f}, end {end_load[0]:.2f}")


if __name__ == "__main__":
    main()
