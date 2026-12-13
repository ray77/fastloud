#!/usr/bin/env python3
# SPDX-License-Identifier: LGPL-2.1-or-later
"""profile — sampling profile of a command, summarized by library and function.

Starts the command, waits --delay seconds (skip start-up / loading), samples
it for --duration seconds and writes to work/profile/<stamp>[-label]/:

  raw.txt       raw profiler output (macOS `sample`, Linux `perf report`)
  summary.json  shares per library, self time and inclusive time per function
  summary.txt   the same as a readable table (also printed)

Shares are of *busy* samples: samples whose top frame is a known wait/sleep
function (idle worker threads, queue waits) are counted separately.

Function names of FFmpeg's static functions (e.g. ebur128_calc_gating_block)
only appear with an FFmpeg build that keeps its symbols, see
scripts/build-ffmpeg.sh.

Usage:
  scripts/profile.py [--delay 2] [--duration 10] [--label X] -- CMD ARGS...
Example:
  scripts/profile.py --duration 15 -- target/release/fastloud pcm IN /dev/null \\
      --format f32le --sample-rate 48000 --lufs -16 --lra 11 --true-peak -1.5
"""

import argparse
import json
import re
import shutil
import subprocess
import sys
import time
from collections import defaultdict
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
WAIT = re.compile(r"^(__psynch_\w+|__semwait_signal|semaphore_\w+|mach_msg\w*|__workq_kernreturn|kevent\w*|"
                  r"__ulock_wait\w*|__select|poll|read|__read_nocancel|nanosleep|__sleep|usleep|"
                  r"_pthread_cond_wait|pthread_cond_wait|futex_wait|syscall|start_wqthread|__open|__close)$")
# macOS `sample` call graph lines:
#   "    + ! : | 1234 func  (in lib) + 12 [0x...]"      (symbolized)
#   "    + ! : | 1234 ???  (in lib)  load address ..."   (no symbols)
#   "    3760 Thread_3225907   DispatchQueue_1: ..."     (thread root)
CG = re.compile(r"^(?P<indent>[\s+!:|]*)(?P<n>\d+)\s+(?P<fn>.+?)\s+\(in (?P<lib>[^)]+)\)")
THREAD = re.compile(r"^(?P<indent>\s*)(?P<n>\d+)\s+(?P<fn>Thread_\d+)")


def demangle(fn):
    """Rough Rust v0 demangling (`_RNvNtCs..._8fastloud8pipeline10render_pcm`
    -> `fastloud::pipeline::render_pcm`); other names unchanged."""
    if not fn.startswith("_R"):
        return fn
    s = re.sub(r"C[sS][0-9A-Za-z]*_", "", fn[2:])  # crate disambiguators
    out, i = [], 0
    while i < len(s):
        m = re.match(r"(\d+)(_?)", s[i:])
        if not m:
            i += 1
            continue
        n = int(m[1])
        j = i + len(m[0])
        ident = s[j:j + n]
        if n and len(ident) == n and re.fullmatch(r"[A-Za-z_][A-Za-z0-9_]*", ident):
            if not out or out[-1] != ident:
                out.append(ident)
            i = j + n
        else:
            i += len(m[1])
    return "::".join(out) if out else fn


def parse_sample(text):
    """Builds the call tree of every thread; returns
    (self_busy, inclusive_busy, lib_busy, wait_total, total) in samples."""
    sys.setrecursionlimit(100000)
    roots, stack, in_cg = [], [], False
    for line in text.splitlines():
        if line.startswith("Call graph:"):
            in_cg = True
            continue
        if not in_cg:
            continue
        if line.startswith("Total number in stack") or line.startswith("Sort by top of stack"):
            break
        m = CG.match(line) or THREAD.match(line)
        if not m:
            continue
        depth = len(m["indent"])
        lib = m.groupdict().get("lib") or ""
        node = dict(depth=depth, key=(demangle(m["fn"].strip()), lib), n=int(m["n"]), kids=[])
        while stack and stack[-1]["depth"] >= depth:
            stack.pop()
        (stack[-1]["kids"] if stack else roots).append(node)
        stack.append(node)

    self_c, incl, lib_c = defaultdict(int), defaultdict(int), defaultdict(int)
    tot = {"wait": 0, "all": 0}

    def busy(node):
        own = node["n"] - sum(k["n"] for k in node["kids"])
        b = 0
        if own > 0:
            if WAIT.match(node["key"][0]):
                tot["wait"] += own
            else:
                b = own
                self_c[node["key"]] += own
                lib_c[node["key"][1]] += own
        node["busy"] = b + sum(busy(k) for k in node["kids"])
        return node["busy"]

    def walk(node, anc):
        if node["key"] not in anc:
            incl[node["key"]] += node["busy"]
        for k in node["kids"]:
            walk(k, anc | {node["key"]})

    for r in roots:
        tot["all"] += r["n"]
        busy(r)
        walk(r, frozenset())
    return self_c, incl, lib_c, tot["wait"], tot["all"]


def parse_perf(text):
    """`perf report --stdio --no-children --sort dso,sym` -> self/lib counts (percent based)."""
    self_c, lib_c = defaultdict(float), defaultdict(float)
    for line in text.splitlines():
        m = re.match(r"^\s+([\d.]+)%\s+(\S+)\s+\[.\]\s+(.+)$", line)
        if m:
            pct, lib, fn = float(m[1]), m[2], m[3].strip()
            self_c[(fn, lib)] += pct
            lib_c[lib] += pct
    return self_c, {}, lib_c, 0, 100.0


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--delay", type=float, default=2.0)
    ap.add_argument("--duration", type=float, default=10.0)
    ap.add_argument("--interval-ms", type=int, default=1)
    ap.add_argument("--top", type=int, default=30)
    ap.add_argument("--label", default="")
    ap.add_argument("--keep-running", action="store_true", help="let the command finish instead of stopping it")
    ap.add_argument("cmd", nargs=argparse.REMAINDER)
    a = ap.parse_args()
    cmd = a.cmd[1:] if a.cmd and a.cmd[0] == "--" else a.cmd
    if not cmd:
        ap.error("no command")
    out = ROOT / "work" / "profile" / (time.strftime("%Y%m%d-%H%M%S") + (f"-{a.label}" if a.label else ""))
    out.mkdir(parents=True)
    raw = out / "raw.txt"

    if sys.platform == "darwin":
        proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        time.sleep(a.delay)
        if proc.poll() is not None:
            sys.exit(f"command ended after {a.delay}s (exit {proc.returncode}) before sampling started")
        s = subprocess.run(["/usr/bin/sample", str(proc.pid), str(int(max(1, a.duration))), str(a.interval_ms),
                            "-mayDie", "-file", str(raw)], capture_output=True, text=True)
        if not a.keep_running and proc.poll() is None:
            proc.terminate()
        proc.wait()
        if s.returncode != 0 or not raw.exists():
            sys.exit(f"sample failed: {s.stderr[-2000:]}")
        self_c, incl, lib_c, wait, total = parse_sample(raw.read_text(errors="replace"))
        unit = "samples"
    elif shutil.which("perf"):
        data = out / "perf.data"
        proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        time.sleep(a.delay)
        subprocess.run(["perf", "record", "-g", "-o", str(data), "-p", str(proc.pid), "--", "sleep", str(a.duration)],
                       capture_output=True)
        if not a.keep_running and proc.poll() is None:
            proc.terminate()
        proc.wait()
        rep = subprocess.run(["perf", "report", "-i", str(data), "--stdio", "--no-children", "--sort", "dso,sym"],
                             capture_output=True, text=True)
        raw.write_text(rep.stdout)
        self_c, incl, lib_c, wait, total = parse_perf(rep.stdout)
        unit = "percent"
    else:
        sys.exit("no profiler: needs macOS `sample` or Linux `perf`")

    busy = sum(self_c.values()) or 1
    lines = [f"command: {' '.join(cmd)}",
             f"sampled {a.duration:g}s after {a.delay:g}s; {total} {unit}, {wait} waiting, {busy} busy", "",
             "by library (share of busy):"]
    libs = sorted(lib_c.items(), key=lambda kv: -kv[1])
    for lib, n in libs:
        if n / busy >= 0.002:
            lines.append(f"  {100 * n / busy:6.1f}%  {lib}")
    lines += ["", f"self time, top {a.top} (share of busy):"]
    top_self = sorted(self_c.items(), key=lambda kv: -kv[1])[:a.top]
    for (fn, lib), n in top_self:
        lines.append(f"  {100 * n / busy:6.1f}%  {fn}  [{lib}]")
    if incl:
        lines += ["", "inclusive time >= 1% (share of busy, excluding thread entry points):"]
        skip = re.compile(r"^(Thread_\d+|thread_start|_pthread_start|start|main|std::.*|core::.*)$")
        for (fn, lib), n in sorted(incl.items(), key=lambda kv: -kv[1]):
            if n / busy < 0.01 or skip.match(fn) or WAIT.match(fn):
                continue
            lines.append(f"  {100 * n / busy:6.1f}%  {fn}  [{lib}]")
    text = "\n".join(lines)
    print(text)
    (out / "summary.txt").write_text(text + "\n")
    (out / "summary.json").write_text(json.dumps(dict(
        command=cmd, delay=a.delay, duration=a.duration, unit=unit, total=total, waiting=wait, busy=busy,
        libraries={k: v for k, v in libs},
        self=[dict(function=fn, library=lib, count=n, share=n / busy) for (fn, lib), n in top_self],
        inclusive=[dict(function=fn, library=lib, count=n, share=n / busy)
                   for (fn, lib), n in sorted(incl.items(), key=lambda kv: -kv[1]) if n / busy >= 0.005],
    ), indent=2))
    print(f"\n-> {out}")


if __name__ == "__main__":
    main()
