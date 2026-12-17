#!/usr/bin/env python3
# SPDX-License-Identifier: LGPL-2.1-or-later
"""ffref — run FastLoud and the ffmpeg CLI reference on the same input and
verify that FastLoud is bit-identical.

For every selected audio stream it compares:
  * loudnorm statistics of the analysis pass (all ten printed values)
  * loudnorm statistics of the normalization pass
  * SHA-256 of the normalized PCM (encoder input, packed f32le)
  * SHA-256 of every output stream's packet data (encoded audio + copies)
  * audio packet timestamps (pts/dts/duration)
  * stream dispositions, tags (minus stale statistics tags), chapters

The ffmpeg reference is the classic recipe: pass 1 with print_format=json,
pass 2 with measured_* / offset / linear=true, encoder and sample rate of the
source (`-c:a <src codec> -b:a <src bitrate> -ar <src rate>`, FastLoud's
default), with FastLoud's output rule (D17): where FFmpeg has no stable
encoder for the source codec (TrueHD, DTS) `-c:a ac3 -b:a 640k`, and a layout
the encoder cannot store mixed down before loudnorm
(`-af aresample=ochl=5.1(side),loudnorm=...`). No large PCM files are
written: ffmpeg hashes the PCM with its `hash` muxer and FastLoud with
--hash-pcm.

Usage:
  scripts/ffref.py INPUT [--lufs -16 --lra 11 --tp -1.5] [--passes 2]
                   [--audio all|0,1] [--codec NAME] [--bitrate 384k]
                   [--workdir work/ref] [--keep]
Exit code 0 = identical, 1 = mismatch, 2 = error.
"""

import argparse
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
EXE = "fastloud.exe" if os.name == "nt" else "fastloud"
# Reference encoder name per source codec where the CLI's default encoder for the
# name differs from the one FastLoud selects by codec id (native `opus` is experimental).
ENC_NAME = {"opus": "libopus", "dts": "dca"}
# FastLoud's output rule (D17): fallback encoder and bit rate, downmix layout.
FALLBACK_ENC, FALLBACK_BIT_RATE, DOWNMIX = "ac3", "640000", "5.1(side)"
# Raw PCM codec used to hash the encoder input in the sample format the encoder consumes.
HASH_PCM = {"u8": "pcm_u8", "s16": "pcm_s16le", "s32": "pcm_s32le", "s64": "pcm_s64le",
            "flt": "pcm_f32le", "dbl": "pcm_f64le"}
# Both programs print UTF-8 on every platform; Windows' Python would assume the ANSI code page.
TEXT = dict(capture_output=True, text=True, encoding="utf-8")
STALE = ("BPS", "DURATION", "NUMBER_OF_FRAMES", "NUMBER_OF_BYTES", "_STATISTICS_")


def run(cmd, **kw):
    t0 = time.monotonic()
    p = subprocess.run(cmd, **TEXT, **kw)
    dt = time.monotonic() - t0
    if p.returncode != 0:
        sys.stderr.write(f"command failed ({p.returncode}): {' '.join(map(str, cmd))}\n{p.stderr[-4000:]}\n")
        raise SystemExit(2)
    return p, dt


def ffprobe_json(path, *args):
    p, _ = run(["ffprobe", "-v", "error", "-of", "json", *args, str(path)])
    return json.loads(p.stdout)


def encoder_info(name):
    """Capabilities of an ffmpeg encoder: experimental?, supported layouts (None = any)."""
    p = subprocess.run(["ffmpeg", "-hide_banner", "-h", f"encoder={name}"], **TEXT)
    lines = (p.stdout + p.stderr).splitlines()
    if not lines or not lines[0].startswith("Encoder "):
        return None
    caps = next((l for l in lines if "General capabilities:" in l), "") + " "
    lay = next((l.split(":", 1)[1] for l in lines if "Supported channel layouts:" in l), None)
    rates = next(([int(x) for x in l.split(":", 1)[1].split()] for l in lines if "Supported sample rates:" in l), None)
    return {"experimental": " exp " in caps, "layouts": lay, "rates": rates}


def guessed_layouts(path):
    """Layouts the ffmpeg CLI guesses for audio streams known only by channel count (by stream index)."""
    p = subprocess.run(["ffmpeg", "-hide_banner", "-v", "warning", "-i", str(path), "-map", "0:a", "-t", "0",
                        "-f", "null", "-"], **TEXT)
    return {int(m.group(1)): m.group(2) for m in re.finditer(r"aist#0:(\d+)/\S+ @ \S+\] Guessed Channel Layout: (\S+)",
                                                              p.stderr)}


def output_plan(s, codec, bitrate):
    """Encoder, bit rate, sample rate and downmix layout for audio stream `s` (FastLoud's plan_output, D17)."""
    fallback = False
    if codec:
        name = codec
    else:
        name = ENC_NAME.get(s["codec_name"], s["codec_name"])
        info = encoder_info(name)
        if info is None or info["experimental"]:
            name, fallback = FALLBACK_ENC, True
    info = encoder_info(name) or {"layouts": None, "rates": None}
    br = bitrate or (FALLBACK_BIT_RATE if fallback else (None if codec else s.get("bit_rate")))
    rate = int(s["sample_rate"])
    if info["rates"] and rate not in info["rates"]:
        rate = min(info["rates"], key=lambda r: (abs(r - rate), -r))  # closest, higher on a tie
    lay = s.get("channel_layout")
    downmix = DOWNMIX if info["layouts"] and lay and f" {lay} " not in f" {info['layouts']} " else None
    return name, br, downmix, str(rate)


def fmt(v):
    return format(v, "g") if isinstance(v, float) else str(v)


def loudnorm(i, lra, tp, measured=None, extra=""):
    f = f"loudnorm=I={fmt(i)}:LRA={fmt(lra)}:TP={fmt(tp)}"
    if measured:
        f += (f":measured_I={measured['input_i']}:measured_LRA={measured['input_lra']}"
              f":measured_TP={measured['input_tp']}:measured_thresh={measured['input_thresh']}"
              f":offset={measured['target_offset']}")
    f += ":linear=true:dual_mono=false"
    return f + extra


def finite(stats):
    if not stats:
        return False
    try:
        return all(abs(float(stats[k])) != float("inf") for k in
                   ("input_i", "input_lra", "input_tp", "input_thresh", "target_offset"))
    except (ValueError, KeyError):
        return False


def stream_hashes(path):
    p, _ = run(["ffmpeg", "-nostdin", "-v", "error", "-i", str(path), "-map", "0", "-c", "copy",
                "-f", "streamhash", "-hash", "sha256", "-"])
    return [line.strip() for line in p.stdout.splitlines() if line.strip()]


def packet_timestamps(path, stream=None):
    """Yields (stream index, "pts,dts,duration") of every packet, read while ffprobe runs."""
    cmd = ["ffprobe", "-v", "error", *([] if stream is None else ["-select_streams", str(stream)]),
           "-show_entries", "packet=stream_index,pts,dts,duration", "-of", "csv=p=0", str(path)]
    with subprocess.Popen(cmd, stdout=subprocess.PIPE, text=True, encoding="utf-8") as p:
        for line in p.stdout:
            f = line.rstrip().split(",")  # side data adds empty fields or lines
            if len(f) >= 4:
                yield int(f[0]), ",".join(f[1:4])
    if p.returncode != 0:
        raise SystemExit(f"ffprobe failed ({p.returncode}): {path}")


def timestamp_digests(path):
    """Per stream index: number of packets and hash of their timestamps."""
    count, digest = {}, {}
    for i, ts in packet_timestamps(path):
        count[i] = count.get(i, 0) + 1
        digest.setdefault(i, hashlib.sha256()).update(f"{ts}\n".encode())
    return {i: (n, digest[i].hexdigest()) for i, n in count.items()}


def timestamp_differences(fastloud, ffmpeg):
    """Per differing stream: packets in both files, packets that differ and the first of them."""
    a, b = timestamp_digests(fastloud), timestamp_digests(ffmpeg)
    out = {}
    for i in sorted(a.keys() | b.keys()):
        if a.get(i) == b.get(i):
            continue
        out[i] = {"packets": [a.get(i, (0,))[0], b.get(i, (0,))[0]], "different": 0}
        pairs = zip(packet_timestamps(fastloud, i), packet_timestamps(ffmpeg, i))
        for n, ((_, x), (_, y)) in enumerate(pairs):
            if x != y:
                out[i]["different"] += 1
                out[i].setdefault("first", {"packet": n, "fastloud": x, "ffmpeg": y})
    return out


def container_summary(path):
    j = ffprobe_json(path, "-show_streams", "-show_chapters", "-show_format")
    streams = []
    for s in j["streams"]:
        tags = {k: v for k, v in s.get("tags", {}).items()
                if not k.upper().startswith(STALE) and k.lower() != "encoder"}
        streams.append({"index": s["index"], "type": s["codec_type"], "codec": s.get("codec_name"),
                        "disposition": s.get("disposition"), "tags": tags,
                        "sample_rate": s.get("sample_rate"), "channel_layout": s.get("channel_layout")})
    chapters = [(c["start_time"], c["end_time"], c.get("tags", {}).get("title")) for c in j.get("chapters", [])]
    fmt_tags = {k: v for k, v in j["format"].get("tags", {}).items() if k.lower() != "encoder"}
    return {"streams": streams, "chapters": chapters, "format_tags": fmt_tags}


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("input", type=Path)
    ap.add_argument("--lufs", type=float, default=-24.0)
    ap.add_argument("--lra", type=float, default=7.0)
    ap.add_argument("--tp", type=float, default=-2.0)
    ap.add_argument("--passes", type=int, default=2, choices=(1, 2))
    ap.add_argument("--audio", default="all")
    ap.add_argument("--codec", help="fastloud --codec (default: source codec, D17 fallback)")
    ap.add_argument("--bitrate", help="fastloud --bitrate, e.g. 384k")
    ap.add_argument("--container", help="extension of the output files, e.g. mkv (default: that of the input)")
    ap.add_argument("--workdir", type=Path, default=ROOT / "work" / "ref")
    ap.add_argument("--fastloud", type=Path, default=ROOT / "target" / "release" / EXE)
    ap.add_argument("--keep", action="store_true", help="keep output media files")
    ap.add_argument("--backend", help="fastloud --backend (reference|native|auto)")
    ap.add_argument("--tracks", choices=("sequential", "parallel"),
                    help="fastloud --tracks (default: fastloud's default, sequential)")
    ap.add_argument("--skip-ffmpeg-container", action="store_true",
                    help="only compare stats + PCM hashes (no reference mkv)")
    a = ap.parse_args()
    for f in (sys.stdout, sys.stderr):
        f.reconfigure(encoding="utf-8")  # the ANSI code page on Windows

    # ffmpeg runs in the work directory: the names of the stats files stay free
    # of `:` and `\`, which are special in a filter description.
    a.input = a.input.resolve()
    if not a.fastloud.exists():
        sys.exit(f"{a.fastloud} not found: run `cargo build --release` first")
    stamp = time.strftime("%Y%m%d-%H%M%S")
    wd = (a.workdir / f"{a.input.stem[:40]}-{stamp}").resolve()
    wd.mkdir(parents=True, exist_ok=True)

    probe = ffprobe_json(a.input, "-show_streams")
    audio = [s for s in probe["streams"] if s["codec_type"] == "audio"]
    for idx, lay in guessed_layouts(a.input).items():
        for s in audio:
            if s["index"] == idx and not s.get("channel_layout"):
                s["channel_layout"] = lay
    sel = list(range(len(audio))) if a.audio == "all" else [int(x) for x in a.audio.split(",")]
    ext = f".{a.container}" if a.container else a.input.suffix
    report = {"input": str(a.input), "params": {"I": a.lufs, "LRA": a.lra, "TP": a.tp},
              "passes": a.passes, "audio": sel, "workdir": str(wd), "timings": {}, "checks": []}

    def check(name, ok, detail=None):
        report["checks"].append({"name": name, "ok": bool(ok), "detail": detail})
        print(f"  [{'ok' if ok else 'MISMATCH'}] {name}" + ("" if ok or detail is None else f": {detail}"))

    # ---------------------------------------------------------- FastLoud ---
    fl_out = wd / f"fastloud{ext}"
    cmd = [str(a.fastloud), "-q", "normalize", str(a.input), str(fl_out), "-y", "--json", "--hash-pcm",
           "--passes", str(a.passes), "--lufs", fmt(a.lufs), "--lra", fmt(a.lra), "--true-peak", fmt(a.tp),
           "--audio", a.audio]
    if a.backend:
        cmd += ["--backend", a.backend]
    if a.codec:
        cmd += ["--codec", a.codec]
    if a.bitrate:
        cmd += ["--bitrate", a.bitrate]
    if a.tracks:
        cmd += ["--tracks", a.tracks]
    print(f"fastloud: {' '.join(cmd)}")
    p, dt = run(cmd)
    fl = json.loads(p.stdout)
    report["timings"]["fastloud_total"] = dt
    report["timings"]["fastloud_passes"] = [r["seconds"] for r in fl["reports"]]
    fl_pass1 = {s["audio_index"]: s for s in fl["reports"][0]["streams"]} if a.passes == 2 else {}
    fl_final = {s["audio_index"]: s for s in fl["reports"][-1]["streams"]}

    plans = {n: output_plan(audio[n], a.codec, a.bitrate) for n in sel}
    pre = {n: f"aresample=ochl={plans[n][2]}," if plans[n][2] else "" for n in sel}
    for n in sel:
        print(f"a:{n}: {audio[n]['codec_name']} {audio[n].get('channel_layout')} {audio[n]['sample_rate']} Hz"
              f" -> {plans[n][0]} {plans[n][1] or '(encoder default)'} {plans[n][3]} Hz"
              + (f", downmix {plans[n][2]}" if plans[n][2] else ""))

    # ------------------------------------------------------ ffmpeg pass 1 ---
    measured = {}
    if a.passes == 2:
        cmd = ["ffmpeg", "-nostdin", "-hide_banner", "-v", "error", "-y", "-i", str(a.input)]
        for n in sel:
            cmd += ["-map", f"0:a:{n}", "-af",
                    pre[n] + loudnorm(a.lufs, a.lra, a.tp,
                                      extra=f":print_format=json:stats_file=ff-pass1-a{n}.json"),
                    "-f", "null", "-"]
        print("ffmpeg pass 1 ...")
        _, dt = run(cmd, cwd=wd)
        report["timings"]["ffmpeg_pass1"] = dt
        for n in sel:
            measured[n] = json.loads((wd / f"ff-pass1-a{n}.json").read_text())

    # ------------------------------------------------------ ffmpeg pass 2 ---
    ff_out = wd / f"ffmpeg{ext}"
    filters = {n: pre[n] + loudnorm(a.lufs, a.lra, a.tp, measured.get(n) if finite(measured.get(n, {})) else None)
               for n in sel}
    cmd = ["ffmpeg", "-nostdin", "-hide_banner", "-v", "error", "-y", "-i", str(a.input)]
    if not a.skip_ffmpeg_container:
        cmd += ["-map", "0", "-c", "copy"]
        for n in sel:
            s = audio[n]
            enc, br, _, rate = plans[n]
            cmd += [f"-c:a:{n}", enc, f"-ar:a:{n}", rate, f"-filter:a:{n}", filters[n]]
            if br:
                cmd += [f"-b:a:{n}", br]
        cmd += [str(ff_out)]
    for n in sel:
        s = audio[n]
        # FastLoud hashes the encoder input; use the matching sample format (planar -> packed)
        efmt = ffprobe_json(fl_out, "-show_entries", "stream=sample_fmt", "-select_streams", f"a:{n}")
        efmt = efmt["streams"][0]["sample_fmt"].rstrip("p") if efmt["streams"] else "flt"
        pcm_codec = HASH_PCM.get(efmt, "pcm_f32le")
        cmd += ["-map", f"0:a:{n}", "-af", filters[n] + f":print_format=json:stats_file=ff-pass2-a{n}.json",
                "-ar", plans[n][3], "-c:a", pcm_codec, "-f", "hash", "-hash", "sha256",
                str(wd / f"ff-pcm-a{n}.sha256")]
    print("ffmpeg pass 2 ...")
    _, dt = run(cmd, cwd=wd)
    report["timings"]["ffmpeg_pass2_with_pcm_hash"] = dt

    # ----------------------------------------------------------- compare ---
    print("comparing:")
    for n in sel:
        if a.passes == 2:
            ff1 = measured[n]
            fl1 = fl_pass1[n]["stats"]
            diff = {k: (fl1.get(k), v) for k, v in ff1.items() if fl1.get(k) != v}
            check(f"a:{n} pass-1 stats", not diff, diff)
        ff2 = json.loads((wd / f"ff-pass2-a{n}.json").read_text())
        fl2 = fl_final[n]["stats"]
        diff = {k: (fl2.get(k), v) for k, v in ff2.items() if fl2.get(k) != v}
        check(f"a:{n} pass-{a.passes} stats ({ff2['normalization_type']})", not diff, diff)
        ffh = (wd / f"ff-pcm-a{n}.sha256").read_text().strip().split("=", 1)[-1]
        flh = fl_final[n]["pcm_sha256"]
        check(f"a:{n} normalized PCM sha256", ffh == flh, {"fastloud": flh, "ffmpeg": ffh})

    if not a.skip_ffmpeg_container:
        hf, hr = stream_hashes(fl_out), stream_hashes(ff_out)
        check("packet data of all output streams", hf == hr, {"fastloud": hf, "ffmpeg": hr})
        diff = timestamp_differences(fl_out, ff_out)
        check("packet timestamps of all output streams", not diff, diff)
        cf, cr = container_summary(fl_out), container_summary(ff_out)
        check("stream dispositions/tags/codecs", cf["streams"] == cr["streams"],
              [(x, y) for x, y in zip(cf["streams"], cr["streams"]) if x != y])
        check("chapters", cf["chapters"] == cr["chapters"])
        check("global tags", cf["format_tags"] == cr["format_tags"], {"fastloud": cf["format_tags"],
                                                                      "ffmpeg": cr["format_tags"]})

    ok = all(c["ok"] for c in report["checks"])
    report["result"] = "identical" if ok else "MISMATCH"
    t = report["timings"]
    print(f"timings: fastloud {t['fastloud_total']:.1f} s (passes {', '.join(f'{x:.1f}' for x in t['fastloud_passes'])})"
          + (f"; ffmpeg pass1 {t['ffmpeg_pass1']:.1f} s" if "ffmpeg_pass1" in t else "")
          + f"; ffmpeg pass2+pcm-hash {t['ffmpeg_pass2_with_pcm_hash']:.1f} s")
    (wd / "report.json").write_text(json.dumps(report, indent=2))
    if not a.keep:
        for f in (fl_out, ff_out):
            if f.exists():
                f.unlink()
    print(f"RESULT: {report['result']}  (report: {wd / 'report.json'})")
    sys.exit(0 if ok else 1)


if __name__ == "__main__":
    main()
