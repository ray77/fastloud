#!/usr/bin/env python3
# SPDX-License-Identifier: LGPL-2.1-or-later
"""synth — generate synthetic edge-case media with the ffmpeg CLI (lavfi
sources) into work/synth/ and run scripts/ffref.py on each of them.

Cases cover channel layouts / sample rates, codecs (ac3, eac3, aac, flac,
pcm, opus, mp4/aac, and DTS / TrueHD with the AC3 fallback and downmix of
D17), digital silence, very short files around loudnorm's 3 s
lookahead, clipped / very quiet signals, a multi-stream file (video, 2 audio,
SRT, chapters), a signal that ends up in loudnorm's LINEAR mode and files with
broken timestamps.

Usage:
  scripts/synth.py [--only SUBSTR[,..]] [--no-generate] [--no-run] [--list]
Writes work/synth/summary.json and prints a PASS/MISMATCH/ERROR table.
Python 3 standard library only.
"""

import argparse
import json
import re
import subprocess
import sys
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))  # missing with python3 -I
from ebml import shift_timestamps  # noqa: E402

ROOT = Path(__file__).resolve().parent.parent
OUT = ROOT / "work" / "synth"
FFREF = ROOT / "scripts" / "ffref.py"
FF = ["ffmpeg", "-nostdin", "-hide_banner", "-v", "error", "-y"]

DUR = 8  # default seconds


def music(layout, nch, dur=DUR, amp=0.3):
    """Tone bursts + amplitude modulation per channel (gives some LRA)."""
    ex = []
    for c in range(nch):
        f = 180 + 70 * c
        ex.append(f"{amp}*sin(2*PI*{f}*t)*(0.35+0.65*abs(sin(2*PI*0.4*t+{c})))"
                  f"+0.02*(random({c})-0.5)")
    return ["-f", "lavfi", "-i", f"aevalsrc={'|'.join(ex)}:c={layout}:s=%RATE%:d={dur}"]


def src(layout, nch, rate, dur=DUR, amp=0.3):
    a = music(layout, nch, dur, amp)
    a[-1] = a[-1].replace("%RATE%", str(rate))
    return a


def noise(rate, dur=DUR, amp=0.2, color="pink", layout="stereo", seed=1):
    return ["-f", "lavfi", "-i", f"anoisesrc=d={dur}:c={color}:r={rate}:a={amp}:seed={seed}"]


def silence(layout, rate, dur=DUR):
    return ["-f", "lavfi", "-i", f"anullsrc=r={rate}:cl={layout}", "-t", str(dur)]


# Each case: name -> dict(gen=[ffmpeg args after -y, before output], out=filename,
#                         runs=[ffref arg lists], post=function called before generating,
#                         patch=function that changes the generated file)
D = []  # ordered list


def case(name, out, gen, runs=None, post=None, patch=None):
    D.append(dict(name=name, out=out, gen=gen, runs=runs, post=post, patch=patch))


PARAMS = {"def": [], "t16": ["--lufs", "-16", "--lra", "11", "--tp", "-1.5"]}
ALL = [("def", 2), ("t16", 2)]            # default targets + custom, 2 passes
ALL1 = ALL + [("def", 1), ("t16", 1)]     # plus single pass

# --- layouts / rates -------------------------------------------------------
case("mono_48k", "mono_48k.mkv", src("mono", 1, 48000) + ["-c:a", "flac"], ALL1)
case("stereo_44k1", "stereo_44k1.mkv", src("stereo", 2, 44100) + ["-c:a", "flac"], ALL1)
case("5.1side_48k", "surround51_48k.mkv", src("5.1(side)", 6, 48000, 6) + ["-c:a", "flac"], ALL1)
case("7.1_48k", "surround71_48k.mkv", src("7.1", 8, 48000, 6) + ["-c:a", "flac"], ALL)
case("stereo_96k", "stereo_96k.mkv", src("stereo", 2, 96000) + ["-c:a", "flac"], ALL1)
case("mono_22k05", "mono_22k05.mkv", src("mono", 1, 22050) + ["-c:a", "flac"], ALL1)

# --- codecs ---------------------------------------------------------------
case("ac3_stereo", "ac3_stereo.mkv", src("stereo", 2, 48000) + ["-c:a", "ac3", "-b:a", "192k"], ALL1)
case("ac3_5.1", "ac3_51.mkv", src("5.1", 6, 48000, 6) + ["-c:a", "ac3", "-b:a", "448k"], ALL1)
case("eac3_stereo", "eac3_stereo.mkv", src("stereo", 2, 48000) + ["-c:a", "eac3", "-b:a", "224k"], ALL1)
case("eac3_5.1", "eac3_51.mkv", src("5.1", 6, 48000, 6) + ["-c:a", "eac3", "-b:a", "640k"], ALL)
case("aac_stereo", "aac_stereo.mkv", src("stereo", 2, 48000) + ["-c:a", "aac", "-b:a", "128k"], ALL1)
case("aac_5.1", "aac_51.mkv", src("5.1", 6, 48000, 6) + ["-c:a", "aac", "-b:a", "384k"], ALL)
case("aac_mono_22k05", "aac_mono_22k05.mkv", src("mono", 1, 22050) + ["-c:a", "aac", "-b:a", "48k"], ALL)
case("flac_stereo", "flac_stereo.mkv", src("stereo", 2, 48000) + ["-c:a", "flac"], ALL)
case("pcm16_stereo", "pcm_s16le.mkv", src("stereo", 2, 48000) + ["-c:a", "pcm_s16le"], ALL1)
case("pcm24_stereo", "pcm_s24le.mkv", src("stereo", 2, 48000) + ["-c:a", "pcm_s24le"], ALL)
case("opus_stereo", "opus_stereo.mkv", src("stereo", 2, 48000) + ["-c:a", "libopus", "-b:a", "96k"], ALL1)
case("mp4_aac", "aac_stereo.mp4", src("stereo", 2, 44100) + ["-c:a", "aac", "-b:a", "160k"], ALL1)

# --- silence / short files ---------------------------------------------------
case("silence_stereo", "silence_stereo.mkv", silence("stereo", 48000) + ["-c:a", "flac"], ALL1)
case("silence_ac3", "silence_ac3.mkv", silence("stereo", 48000) + ["-c:a", "ac3", "-b:a", "192k"], ALL)
case("short_0.5s", "short_0p5s.mkv", src("stereo", 2, 48000, 0.5) + ["-c:a", "flac"], ALL1)
case("short_2.9s", "short_2p9s.mkv", src("stereo", 2, 48000, 2.9) + ["-c:a", "flac"], ALL1)
case("short_3.1s", "short_3p1s.mkv", src("stereo", 2, 48000, 3.1) + ["-c:a", "flac"], ALL1)
case("short_3.0s_ac3", "short_3p0s_ac3.mkv", src("stereo", 2, 48000, 3.0) + ["-c:a", "ac3", "-b:a", "192k"], ALL)

# --- level extremes -------------------------------------------------------
case("clipped_loud", "clipped.mkv",
     ["-f", "lavfi", "-i", f"aevalsrc=clip(4*sin(2*PI*220*t)*(0.6+0.4*sin(2*PI*0.5*t))\\,-1\\,1)|"
      f"clip(3*sin(2*PI*330*t)\\,-1\\,1):c=stereo:s=48000:d={DUR}", "-c:a", "pcm_s16le"], ALL1)
case("very_quiet", "quiet_m60.mkv",
     noise(48000, DUR, 0.0055) + ["-af", "aformat=channel_layouts=stereo", "-c:a", "flac"], ALL1)

# --- linear mode (steady pink noise; LRA ~0) --------------------------------
case("linear_pink", "linear_pink.mkv",
     noise(48000, 12, 0.1) + ["-af", "aformat=channel_layouts=stereo", "-c:a", "flac"],
     [("lin", 2), ("lin", 1)])
case("linear_pink_ac3", "linear_pink_ac3.mkv",
     noise(48000, 12, 0.1) + ["-af", "aformat=channel_layouts=stereo", "-c:a", "ac3", "-b:a", "192k"],
     [("lin", 2)])
PARAMS["lin"] = ["--lufs", "-24", "--lra", "20", "--tp", "-2"]

# --- extra variants with fixed-frame encoders (isolate flac frame-size effects) ---
AC3 = ["-c:a", "ac3", "-b:a", "192k"]
case("short_0.5s_ac3", "short_0p5s_ac3.mkv", src("stereo", 2, 48000, 0.5) + AC3, ALL1)
case("short_2.9s_ac3", "short_2p9s_ac3.mkv", src("stereo", 2, 48000, 2.9) + AC3, ALL1)
case("short_3.1s_ac3", "short_3p1s_ac3.mkv", src("stereo", 2, 48000, 3.1) + AC3, ALL1)
case("short_2.9s_aac", "short_2p9s_aac.mkv", src("stereo", 2, 48000, 2.9) + ["-c:a", "aac", "-b:a", "128k"], ALL1)
case("quiet_ac3", "quiet_ac3.mkv",
     noise(48000, DUR, 0.0055) + ["-af", "aformat=channel_layouts=stereo"] + AC3, ALL1)
case("silence_aac", "silence_aac.mkv", silence("stereo", 48000) + ["-c:a", "aac", "-b:a", "128k"], ALL1)
case("clipped_hot_f32", "clipped_hot_f32.mkv",
     ["-f", "lavfi", "-i", f"aevalsrc=0.15*sin(2*PI*220*t)+if(lt(mod(t\\,0.5)\\,0.002)\\,1.5*sin(2*PI*1000*t)\\,0)|"
      f"0.15*sin(2*PI*330*t):c=stereo:s=48000:d={DUR}", "-c:a", "pcm_f32le"], ALL1)
case("linear_pink_pcm24", "linear_pink_pcm24.mkv",
     noise(48000, 12, 0.1) + ["-af", "aformat=channel_layouts=stereo", "-c:a", "pcm_s24le"], [("lin", 2)])
case("linear_pink_aac", "linear_pink_aac.mkv",
     noise(48000, 12, 0.1) + ["-af", "aformat=channel_layouts=stereo", "-c:a", "aac", "-b:a", "128k"], [("lin", 2)])

# --- output rule (D17): no stable encoder -> AC3 640k; layouts the encoder
# cannot store are mixed down to 5.1(side) before loudnorm -----------------
EXP = ["-strict", "experimental"]
case("dts_5.1", "dts_51.mkv", src("5.1(side)", 6, 48000, 6) + ["-c:a", "dca", *EXP], ALL1)
case("dts_stereo", "dts_stereo.mkv", src("stereo", 2, 48000) + ["-c:a", "dca", *EXP], ALL)
case("truehd_5.1", "truehd_51.mkv", src("5.1(side)", 6, 48000, 6) + ["-c:a", "truehd", *EXP], ALL1)
case("truehd_stereo", "truehd_stereo.mkv", src("stereo", 2, 48000) + ["-c:a", "truehd", *EXP], ALL)
case("truehd_5.1_96k", "truehd_51_96k.mkv", src("5.1(side)", 6, 96000, 6) + ["-c:a", "truehd", *EXP], ALL)
PARAMS["ac3"] = PARAMS["t16"] + ["--codec", "ac3"]
PARAMS["eac3"] = PARAMS["t16"] + ["--codec", "eac3", "--bitrate", "768k"]
PARAMS["linac3"] = ["--lufs", "-24", "--lra", "20", "--tp", "-2", "--codec", "ac3"]
case("flac_7.1_to_ac3", "flac_71.mkv", src("7.1", 8, 48000, 6) + ["-c:a", "flac"], [("ac3", 2), ("ac3", 1)])
case("pcm24_7.1_to_eac3", "pcm24_71.mkv", src("7.1", 8, 48000, 6) + ["-c:a", "pcm_s24le"], [("eac3", 2)])
case("aac_7.1_to_ac3", "aac_71.mkv", src("7.1", 8, 48000, 6) + ["-c:a", "aac", "-b:a", "512k"], [("ac3", 2), ("ac3", 1)])
case("flac_6.1_to_ac3", "flac_61.mkv", src("6.1", 7, 48000, 6) + ["-c:a", "flac"], [("ac3", 2)])
case("flac_7.1_96k_to_ac3", "flac_71_96k.mkv", src("7.1", 8, 96000, 6) + ["-c:a", "flac", "-sample_fmt", "s32"],
     [("ac3", 2)])
case("linear_noise_7.1_to_ac3", "linear_noise_71.mkv",
     ["-f", "lavfi", "-i", "aevalsrc=" + "|".join(f"0.1*(random({c})-0.5)" for c in range(8)) + ":c=7.1:s=48000:d=12",
      "-c:a", "flac"], [("linac3", 2)])

# --- multi-stream: video + 2 audio + srt + chapters -------------------------
META = OUT / "chapters.ffmeta"
SRT = OUT / "subs.srt"


def prep_multi():
    META.write_text(""";FFMETADATA1
title=Synthetic multi
[CHAPTER]
TIMEBASE=1/1000
START=0
END=3000
title=One
[CHAPTER]
TIMEBASE=1/1000
START=3000
END=8000
title=Two
""", newline="\n")
    SRT.write_text("1\n00:00:00,500 --> 00:00:02,500\nHello\n\n2\n00:00:03,000 --> 00:00:05,000\nWorld\n",
                   newline="\n")


case("multi_stream", "multi.mkv",
     ["-f", "lavfi", "-i", f"testsrc=s=320x180:r=25:d={DUR}",
      *src("stereo", 2, 48000), *src("5.1", 6, 48000, DUR),
      "-i", str(SRT), "-i", str(META),
      "-map", "0:v", "-map", "1:a", "-map", "2:a", "-map", "3:s", "-map_metadata", "4", "-map_chapters", "4",
      "-c:v", "libx264" if False else "mpeg4", "-q:v", "5",
      "-c:a:0", "aac", "-b:a:0", "128k", "-c:a:1", "ac3", "-b:a:1", "384k", "-c:s", "srt",
      "-metadata:s:a:0", "language=eng", "-metadata:s:a:0", "title=Stereo AAC",
      "-metadata:s:a:1", "language=deu", "-disposition:a:1", "default"],
     ALL + [("def", 1)], post=prep_multi)
case("video_plus_audio_mp4", "video_aac.mp4",
     ["-f", "lavfi", "-i", f"testsrc=s=160x120:r=25:d={DUR}", *src("stereo", 2, 48000),
      "-c:v", "mpeg4", "-c:a", "aac", "-b:a", "128k"], [("def", 2)])

# --- broken timestamps (D30): ffmpeg repairs them on the way to the muxer ------
# Tracks of the Matroska files: 1 video with B-frames, 2 and 3 audio.
VIDEO_2_AUDIO = ["-f", "lavfi", "-i", f"testsrc=s=160x120:r=25:d={DUR}", *src("stereo", 2, 48000),
                 *src("mono", 1, 48000), "-map", "0", "-map", "1", "-map", "2", "-bf", "2", "-g", "25",
                 "-c:a", "ac3", "-b:a", "192k"]
PARAMS["one"] = ["--audio", "0"]  # the other track is copied
PARAMS["mkv"] = ["--container", "mkv"]
PARAMS["ts"] = ["--container", "ts"]
PARAMS["mpg"] = ["--container", "mpg"]
PARAMS["onets"] = PARAMS["one"] + PARAMS["ts"]


def broken(*shifts):
    return lambda path: shift_timestamps(path, shifts)


def clock_jump(path):
    """Appends the file to itself with a clock that is 100 s ahead, then once more without."""
    late = path.with_name("late.ts")
    p = sh(FF + ["-i", str(path), "-map", "0", "-c", "copy", "-output_ts_offset", "100", str(late)])
    if p.returncode != 0:
        raise SystemExit(p.stderr)
    first = path.read_bytes()
    path.write_bytes(first + late.read_bytes() + first)
    late.unlink()


case("ts_video_jumps_back", "ts_video_jumps_back.mkv", VIDEO_2_AUDIO + ["-c:v", "mpeg4"], [("def", 1)],
     patch=broken((1, 100, 30, -200)))
case("ts_all_tracks_jump", "ts_all_tracks_jump.mkv", VIDEO_2_AUDIO + ["-c:v", "mpeg4"], [("def", 2), ("one", 1)],
     patch=broken((1, 50, 40, -300), (2, 60, 20, -150), (3, 70, 30, 700), (3, 150, 10, -200)))
case("ts_first_frame_late", "ts_first_frame_late.mkv", VIDEO_2_AUDIO + ["-c:v", "mpeg4"], [("def", 1), ("one", 1)],
     patch=broken((1, 0, 1, 82), (2, 0, 10000, 90), (3, 0, 10000, 90)))
case("ts_unknown", "ts_unknown.mkv", VIDEO_2_AUDIO + ["-c:v", "mpeg4"], [("def", 1)],
     patch=broken((1, 1, 4, -600)))
case("ts_clock_jumps", "ts_clock_jumps.ts", VIDEO_2_AUDIO + ["-c:v", "mpeg2video"], [("mkv", 1), ("ts", 2)],
     patch=clock_jump)
# MPEG muxers take no two packets with the same dts, unlike Matroska and MP4, and their clock is finer than
# Matroska's: the copied track 3 starts 1 ms before 0, where the CLI does not round to the nearest tick
case("ts_mpeg_output", "ts_mpeg_output.mkv", VIDEO_2_AUDIO + ["-c:v", "mpeg2video"],
     [("ts", 1), ("mpg", 1), ("onets", 1)], patch=broken((1, 50, 40, -300), (2, 60, 20, -150), (3, 0, 10000, 4)))


def sh(cmd, **kw):
    return subprocess.run(cmd, capture_output=True, text=True, encoding="utf-8", **kw)


def generate(c):
    dest = OUT / c["out"]
    if c["post"]:
        c["post"]()
    cmd = FF + c["gen"] + [str(dest)]
    # inputs are given first (options after -i apply to the output)
    p = sh(cmd)
    if p.returncode != 0:
        return False, p.stderr[-800:]
    if c["patch"]:
        c["patch"](dest)
    return True, ""


# Cases where the ffmpeg CLI itself fails (verified by hand). FastLoud must fail
# the same way; such runs count as XFAIL instead of ERROR.
#   case name -> (passes label suffix or "*", text expected in FastLoud's error, reason)
XFAIL = {
    "short_2.9s": ("*", "invalid block size",
                   "loudnorm emits the whole 2.9 s as one 139184-sample frame; the CLI sets it as flac "
                   "frame_size and flac rejects it (CLI exit 234)"),
    "clipped_loud": ("p2", "out of range",
                     "measured_I=+1.21 is outside loudnorm's range [-99, 0]; CLI pass 2 fails identically"),
    "ts_unknown": ("*", "unknown timestamp",
                   "Matroska cannot store packets without a timestamp, and the CLI only fills in the dts (CLI exit 234)"),
}


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--only", help="comma separated substrings of case names")
    ap.add_argument("--no-generate", action="store_true")
    ap.add_argument("--no-run", action="store_true")
    ap.add_argument("--list", action="store_true")
    ap.add_argument("--fastloud", help="fastloud binary passed to ffref.py (default: target/release/fastloud)")
    ap.add_argument("--backend", help="fastloud --backend passed to ffref.py")
    ap.add_argument("--tracks", choices=("sequential", "parallel"), help="fastloud --tracks passed to ffref.py")
    a = ap.parse_args()
    sys.stdout.reconfigure(encoding="utf-8")  # the ANSI code page on Windows
    OUT.mkdir(parents=True, exist_ok=True)
    cases = D
    if a.only:
        keys = a.only.split(",")
        cases = [c for c in D if any(k in c["name"] for k in keys)]
    if a.list:
        for c in cases:
            print(c["name"], c["out"])
        return
    results = []
    for c in cases:
        if c["post"]:
            c["post"]()
        if not a.no_generate:
            ok, err = generate(c)
            if not ok:
                print(f"GENERATE FAILED {c['name']}: {err}")
                results.append(dict(case=c["name"], run="generate", result="ERROR", detail=err))
                continue
        if a.no_run:
            continue
        for pk, passes in c["runs"]:
            label = f"{pk}/p{passes}"
            cmd = [sys.executable, "-I", str(FFREF), str(OUT / c["out"]), "--passes", str(passes),
                   *PARAMS[pk], "--workdir", str(OUT / "ref")]
            if a.fastloud:
                cmd += ["--fastloud", a.fastloud]
            if a.backend:
                cmd += ["--backend", a.backend]
            if a.tracks:
                cmd += ["--tracks", a.tracks]
            t0 = time.monotonic()
            p = sh(cmd)
            dt = time.monotonic() - t0
            m = re.search(r"RESULT: (\w+)", p.stdout)
            bad = [l.strip() for l in p.stdout.splitlines() if "[MISMATCH]" in l]
            res = {0: "PASS", 1: "MISMATCH"}.get(p.returncode, "ERROR")
            xf = XFAIL.get(c["name"])
            if res == "ERROR" and xf and (xf[0] == "*" or label.endswith(xf[0])) and xf[1] in (p.stderr + p.stdout):
                res = "XFAIL"
            norm = re.findall(r"pass-\d stats \((\w+)\)", p.stdout)
            print(f"{res:9s} {c['name']:24s} {label:8s} {dt:5.1f}s {','.join(sorted(set(norm)))}", flush=True)
            for b in bad:
                print("     ", b[:300])
            if res == "ERROR":
                print("     ", (p.stderr or p.stdout)[-400:].replace("\n", "\n      "))
            if res == "XFAIL":
                print("      expected failure (ffmpeg CLI fails too):", xf[2])
            results.append(dict(case=c["name"], file=c["out"], run=label, result=res, seconds=round(dt, 1),
                                normalization=sorted(set(norm)), mismatches=bad,
                                stderr=p.stderr[-1500:] if res != "PASS" else ""))
    (OUT / "summary.json").write_text(json.dumps(results, indent=2))
    n = {k: sum(1 for r in results if r["result"] == k) for k in ("PASS", "XFAIL", "MISMATCH", "ERROR")}
    print(f"\nSUMMARY: {n}  -> {OUT / 'summary.json'}")
    sys.exit(0 if not n["MISMATCH"] and not n["ERROR"] else 1)


if __name__ == "__main__":
    main()
