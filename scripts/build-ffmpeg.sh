#!/usr/bin/env bash
# SPDX-License-Identifier: LGPL-2.1-or-later
#
# Out-of-tree build of the pinned FFmpeg (third_party/FFmpeg, tag n9.0.2) with
# debug symbols, for profiling and bit-identity checks against Homebrew's FFmpeg.
#
# Usage:  scripts/build-ffmpeg.sh
#   Build dir:      work/ffmpeg/build-<NAME>   (default NAME=n9.0.2)
#   Install prefix: work/ffmpeg/<NAME>
#   Use with:       PKG_CONFIG_PATH=$PWD/work/ffmpeg/<NAME>/lib/pkgconfig
#
# Environment variables (all optional):
#   NAME          variant name for build dir / prefix           (n9.0.2)
#   OPTFLAGS      optimization flags passed to --optflags       (-Os)
#                 Homebrew's superenv strips every -O* argument and re-adds
#                 -Os for clang, so Homebrew's FFmpeg is effectively built -Os.
#   EXTRA_CFLAGS  appended to --extra-cflags   (e.g. -ffp-contract=off)
#   EXTRA_LDFLAGS appended to --extra-ldflags
#   EXTRA_CONFIGURE  extra arguments for ./configure
#   JOBS          parallel jobs                                 (all cores)
#   CC            compiler                                      (clang)
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
src="$root/third_party/FFmpeg"
name="${NAME:-n9.0.2}"
build="$root/work/ffmpeg/build-$name"
prefix="$root/work/ffmpeg/$name"
jobs="${JOBS:-$(sysctl -n hw.ncpu 2>/dev/null || nproc)}"

[ -x "$src/configure" ] || { echo "missing $src/configure (git submodule update --init)" >&2; exit 1; }
mkdir -p "$build"
cd "$build"

# shellcheck disable=SC2086
"$src/configure" \
  --prefix="$prefix" \
  --cc="${CC:-clang}" \
  --enable-shared --disable-static \
  --enable-pthreads --enable-neon \
  --enable-ffmpeg --enable-ffprobe --disable-ffplay \
  --disable-doc \
  --disable-autodetect --disable-network \
  --enable-debug --disable-stripping \
  --optflags="${OPTFLAGS:--Os}" \
  --extra-cflags="${EXTRA_CFLAGS:-}" \
  --extra-ldflags="${EXTRA_LDFLAGS:-}" \
  ${EXTRA_CONFIGURE:-}

make -j"$jobs"
make install
echo "installed to $prefix"
