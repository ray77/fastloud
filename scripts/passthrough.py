#!/usr/bin/env python3
# SPDX-License-Identifier: LGPL-2.1-or-later
"""passthrough — check that FastLoud passes every stream it does not normalize
through like `ffmpeg -c copy`.

Generates a Matroska file with video, three audio tracks, three subtitle
tracks (stored plain, zlib-compressed and bzip2-compressed, as mkvmerge does
or did), two attachments, a cover picture and chapters, runs FastLoud on it and compares with
`ffmpeg -map 0 -c copy`: packets (time stamps, flags, payload), codec headers
and attachment data, dispositions, tags, chapters. A libavformat without zlib
or bzip2 fails here: it hands the subtitle packets on still compressed.

Usage:
  scripts/passthrough.py [--fastloud BIN] [--keep]
Needs ffmpeg and ffprobe with zlib and bzip2 on PATH. Exit code 0 = identical.
Python 3 standard library only.
"""

import argparse
import bz2
import json
import subprocess
import sys
import tempfile
import zlib
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
STALE = ("BPS", "DURATION", "NUMBER_OF_FRAMES", "NUMBER_OF_BYTES", "_STATISTICS_")

# Matroska element IDs
SEGMENT, SEEKHEAD, CUES, VOID, CRC = 0x18538067, 0x114D9B74, 0x1C53BB6B, 0xEC, 0xBF
TRACKS, TRACK, TRACK_NUMBER = 0x1654AE6B, 0xAE, 0xD7
CLUSTER, BLOCK_GROUP, BLOCK, SIMPLE_BLOCK = 0x1F43B675, 0xA0, 0xA1, 0xA3
UNKNOWN_SIZE = (1 << 56) - 1


def run(cmd):
    p = subprocess.run([str(c) for c in cmd], capture_output=True, text=True)
    if p.returncode != 0:
        sys.exit(f"command failed ({p.returncode}): {' '.join(map(str, cmd))}\n{p.stderr[-3000:]}")
    return p.stdout


# --- just enough EBML to compress the packets of a track ---------------------

def read_id(b, i):
    n = 1
    while not b[i] & (0x80 >> (n - 1)):
        n += 1
    return int.from_bytes(b[i:i + n], "big"), i + n


def read_size(b, i):
    n = 1
    while not b[i] & (0x80 >> (n - 1)):
        n += 1
    v = int.from_bytes(b[i:i + n], "big") & ((1 << (7 * n)) - 1)
    return (None if v == (1 << (7 * n)) - 1 else v), i + n


def elements(b):
    i = 0
    while i < len(b):
        ident, i = read_id(b, i)
        size, i = read_size(b, i)
        end = len(b) if size is None else i + size
        yield ident, b[i:end]
        i = end


def element(ident, body):
    return ident.to_bytes((ident.bit_length() + 7) // 8, "big") + (
        (1 << 56) | len(body)).to_bytes(8, "big") + body


def compress_track(entry, algo):
    """TrackEntry with a ContentEncoding: all frames compressed with `algo`."""
    uint = lambda ident, v: element(ident, bytes([v]))
    encoding = uint(0x5031, 0) + uint(0x5032, 1) + uint(0x5033, 0) + element(0x5034, uint(0x4254, algo))
    return entry + element(0x6D80, element(0x6240, encoding))


def compress_block(body, packers):
    track, i = read_size(body, 0)
    pack = packers.get(track)
    return body if pack is None else body[:i + 3] + pack(body[i + 3:])


def compress_tracks(src, dst, algos):
    """Copies a Matroska file, compressing tracks: {track number: algorithm}.
    Cues and seek head are left out, their positions would be wrong."""
    packers = {t: {0: zlib.compress, 1: bz2.compress}[a] for t, a in algos.items()}
    out = b""
    for ident, body in elements(src.read_bytes()):
        if ident != SEGMENT:
            out += element(ident, body)
            continue
        seg = b""
        for sid, part in elements(body):
            if sid in (SEEKHEAD, CUES, VOID, CRC):
                continue
            if sid == TRACKS:
                tracks = b""
                for tid, entry in elements(part):
                    if tid == TRACK:
                        number = int.from_bytes(dict(elements(entry))[TRACK_NUMBER], "big")
                        if number in algos:
                            entry = compress_track(entry, algos[number])
                    if tid != CRC:
                        tracks += element(tid, entry)
                part = tracks
            elif sid == CLUSTER:
                cluster = b""
                for cid, x in elements(part):
                    if cid == SIMPLE_BLOCK:
                        x = compress_block(x, packers)
                    elif cid == BLOCK_GROUP:
                        x = b"".join(element(g, compress_block(y, packers) if g == BLOCK else y)
                                     for g, y in elements(x))
                    if cid != CRC:
                        cluster += element(cid, x)
                part = cluster
            seg += element(sid, part)
        out += element(SEGMENT, seg)
    dst.write_bytes(out)


# --- test file and comparison -------------------------------------------------

def generate(d):
    def srt(name, word):
        stamp = lambda s: f"00:00:{int(s):02d},{int(s * 1000) % 1000:03d}"
        (d / name).write_text("\n".join(
            f"{k + 1}\n{stamp(k * 0.9)} --> {stamp(k * 0.9 + 0.7)}\n{word} line {k} {word * 12}\n"
            for k in range(11)))
        return ["-i", d / name]

    (d / "font.ttf").write_bytes(bytes(i * i % 251 for i in range(20000)))
    (d / "note.txt").write_text("an attached note\n" * 40)
    run(["ffmpeg", "-nostdin", "-v", "error", "-y", "-f", "lavfi", "-i", "testsrc=size=64x64", "-frames:v", "1",
         "-update", "1", d / "cover.png"])
    (d / "meta.txt").write_text(";FFMETADATA1\ntitle=Passthrough\n" + "".join(
        f"[CHAPTER]\nTIMEBASE=1/1000\nSTART={a}\nEND={b}\ntitle=Chapter {k}\n"
        for k, (a, b) in enumerate([(0, 2500), (2500, 6100), (6100, 10000)], 1)))
    tone = lambda f, layout: ["-f", "lavfi", "-i", f"sine={f}:r=48000:d=10,aformat=channel_layouts={layout}"]
    plain, packed = d / "plain.mkv", d / "in.mkv"
    run(["ffmpeg", "-nostdin", "-v", "error", "-y",
         "-f", "lavfi", "-i", "testsrc=size=320x180:rate=25:d=10", *tone(330, "5.1(side)"), *tone(440, "stereo"),
         *tone(550, "mono"), *srt("a.srt", "plain"), *srt("b.srt", "zlib"), *srt("c.srt", "bzip"), "-i", d / "meta.txt",
         *[x for k in range(7) for x in ("-map", str(k))], "-map_metadata", "7", "-map_chapters", "7",
         "-c:v", "mpeg4", "-c:a:0", "ac3", "-c:a:1", "aac", "-c:a:2", "flac", "-c:s", "srt",
         "-metadata:s:a:0", "language=ger", "-metadata:s:a:1", "language=eng", "-metadata:s:a:2", "language=fre",
         "-metadata:s:a:2", "title=Commentary", "-disposition:a:1", "default", "-disposition:a:2", "comment",
         "-metadata:s:s:1", "language=ger", "-disposition:s:1", "default+forced",
         "-attach", d / "font.ttf", "-metadata:s:t:0", "mimetype=application/x-truetype-font",
         "-attach", d / "note.txt", "-metadata:s:t:1", "mimetype=text/plain",
         "-attach", d / "cover.png", "-metadata:s:t:2", "mimetype=image/png", plain])
    # tracks count from 1: video, 3 audio, 3 subtitles
    compress_tracks(plain, packed, {6: 0, 7: 1})
    assert b"zlib line" not in packed.read_bytes() and b"plain line" in packed.read_bytes()
    for k, word in enumerate(["plain", "zlib", "bzip"]):
        text = run(["ffmpeg", "-v", "error", "-i", packed, "-map", f"0:s:{k}", "-f", "srt", "-"])
        if f"{word} line 10" not in text:
            sys.exit(f"ffmpeg on PATH cannot read the {word} subtitle track (built without zlib or bzip2?)")
    return packed


def describe(path):
    """Everything comparable about a file: (streams, packets per stream, chapters, tags)."""
    j = json.loads(run(["ffprobe", "-v", "error", "-of", "json", "-show_data_hash", "sha256", "-show_streams",
                        "-show_packets", "-show_chapters", "-show_format", path]))
    streams = []
    for s in j["streams"]:
        keep = {k: v for k, v in s.items() if k in (
            "codec_name", "codec_type", "codec_tag_string", "profile", "width", "height", "pix_fmt", "sample_rate",
            "channels", "channel_layout", "time_base", "avg_frame_rate", "extradata_size", "extradata_hash",
            "disposition")}
        keep["tags"] = {k: v for k, v in s.get("tags", {}).items() if not k.startswith(STALE)}
        streams.append(keep)
    packets = [[] for _ in streams]
    for p in j.get("packets", []):
        packets[p["stream_index"]].append(
            tuple(p.get(k) for k in ("pts", "dts", "duration", "flags", "size", "data_hash")))
    chapters = [(c["start"], c["end"], c["time_base"], c.get("tags")) for c in j.get("chapters", [])]
    tags = {k: v for k, v in j["format"].get("tags", {}).items() if k.lower() != "encoder"}
    return streams, packets, chapters, tags


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--fastloud", default=str(ROOT / "target/release/fastloud"))
    ap.add_argument("--keep", action="store_true", help="keep the files and say where they are")
    a = ap.parse_args()
    tmp = tempfile.TemporaryDirectory(prefix="fastloud-passthrough-", delete=not a.keep)
    d = Path(tmp.name)
    source = generate(d)
    run(["ffmpeg", "-nostdin", "-v", "error", "-y", "-i", source, "-map", "0", "-c", "copy", d / "ref.mkv"])
    want = describe(d / "ref.mkv")
    n = len(want[0])
    failed = 0
    # (name, options, streams that are copied)
    for name, opts, copied in [
        ("replace a:0", ["--audio", "0"], [k for k in range(n) if k != 1]),
        ("replace all", [], [k for k in range(n) if k not in (1, 2, 3)]),
        ("add a track", ["--add-track", "--audio", "1"], list(range(n))),
        ("add, parallel", ["--add-track", "--audio", "0,2", "--tracks", "parallel"], list(range(n))),
    ]:
        out = d / f"{name.replace(' ', '-').replace(':', '')}.mkv"
        run([a.fastloud, source, out, "-y", "--lufs", "-16", *opts])
        streams, packets, *rest = describe(out)
        # added tracks come before the attachments when the file is read back
        sources = [k for k, x in enumerate(streams) if x["tags"].get("title") != "Night mode"]
        got = ([streams[k] for k in sources], [packets[k] for k in sources], *rest)
        if len(sources) != n:
            sys.exit(f"{name}: {len(sources)} of {n} streams in the output")
        bad = [f"stream {k}: {what}" for k in copied for what, i in (("header, flags or tags", 0), ("packets", 1))
               if got[i][k] != want[i][k]]
        bad += [what for what, i in (("chapters", 2), ("global tags", 3)) if got[i] != want[i]]
        count = sum(len(want[1][k]) for k in copied)
        print(f"{'MISMATCH' if bad else 'PASS':<9} {name:<14} {len(copied)} copied streams, {count} packets, "
              f"{len(want[2])} chapters{': ' + '; '.join(bad) if bad else ''}")
        failed += bool(bad)
    if a.keep:
        print(f"files: {d}")
    sys.exit(1 if failed else 0)


if __name__ == "__main__":
    main()
