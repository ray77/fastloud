# SPDX-License-Identifier: LGPL-2.1-or-later
"""Just enough EBML to rewrite the Matroska files of the test scripts."""

SEGMENT, SEEKHEAD, CUES, VOID, CRC = 0x18538067, 0x114D9B74, 0x1C53BB6B, 0xEC, 0xBF
TRACKS, TRACK, TRACK_NUMBER = 0x1654AE6B, 0xAE, 0xD7
CLUSTER, BLOCK_GROUP, BLOCK, SIMPLE_BLOCK = 0x1F43B675, 0xA0, 0xA1, 0xA3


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


def rewrite(src, dst, block, tracks=lambda part: part):
    """Copies a Matroska file; `block` changes the body of every (Simple)Block,
    `tracks` that of the Tracks element. Cues and seek head are left out, their
    positions would be wrong."""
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
                part = tracks(part)
            elif sid == CLUSTER:
                cluster = b""
                for cid, x in elements(part):
                    if cid == SIMPLE_BLOCK:
                        x = block(x)
                    elif cid == BLOCK_GROUP:
                        x = b"".join(element(g, block(y) if g == BLOCK else y) for g, y in elements(x))
                    if cid != CRC:
                        cluster += element(cid, x)
                part = cluster
            seg += element(sid, part)
        out += element(SEGMENT, seg)
    dst.write_bytes(out)


def shift_timestamps(path, shifts):
    """Moves the timestamps of single packets of a Matroska file (1/1000 s):
    [(track number, first packet, number of packets, offset)]."""
    seen = {}

    def block(body):
        track, i = read_size(body, 0)
        n = seen.get(track, 0)
        seen[track] = n + 1
        ts = int.from_bytes(body[i:i + 2], "big", signed=True)
        ts += sum(offset for t, first, count, offset in shifts if t == track and first <= n < first + count)
        return body[:i] + ts.to_bytes(2, "big", signed=True) + body[i + 2:]

    rewrite(path, path, block)
