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
#         STATIC=1 scripts/build-ffmpeg.sh
#   Static libraries with zlib, bzip2 and libopus, for programs that run without
#   an installed FFmpeg (default NAME=n9.0.2-static). Same source, compiler and
#   optimization as above; LGPL 2.1+ parts only.
#   Use with:       FASTLOUD_FFMPEG_STATIC=$PWD/work/ffmpeg/<NAME>
#   (docs/development.md, "Self-contained build")
#
# Environment variables (all optional):
#   NAME          variant name for build dir / prefix           (n9.0.2)
#   STATIC        1 = static libraries                          (0)
#   OPUS_PREFIX   STATIC=1: prefix with include/opus and lib/libopus.a
#                                        (the opus that pkg-config finds)
#   MACOSX_DEPLOYMENT_TARGET
#                 STATIC=1: oldest macOS the libraries run on   (11.0)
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
static="${STATIC:-0}"
default_name=n9.0.2
[ "$static" = 1 ] && default_name=n9.0.2-static
name="${NAME:-$default_name}"
build="$root/work/ffmpeg/build-$name"
prefix="$root/work/ffmpeg/$name"
jobs="${JOBS:-$(sysctl -n hw.ncpu 2>/dev/null || nproc)}"

[ -x "$src/configure" ] || {
  echo "missing $src/configure, get FFmpeg's source first:" >&2
  echo "  git submodule update --init --checkout --depth 1 third_party/FFmpeg" >&2
  exit 1
}

variant=(--enable-shared --disable-static --enable-debug --disable-stripping)
if [ "$static" = 1 ]; then
  if [ "$(uname)" = Darwin ]; then
    export MACOSX_DEPLOYMENT_TARGET="${MACOSX_DEPLOYMENT_TARGET:-11.0}"
  fi
  # libopus.a moves in next to FFmpeg's libraries: the prefix is complete, and
  # no shared libopus lies beside it for the linker to prefer.
  opus="${OPUS_PREFIX:-$(pkg-config --variable=prefix opus || true)}"
  [ -f "$opus/lib/libopus.a" ] || { echo "no lib/libopus.a in '$opus' (set OPUS_PREFIX)" >&2; exit 1; }
  opus_version="$(PKG_CONFIG_PATH="$opus/lib/pkgconfig" pkg-config --modversion opus)"
  mkdir -p "$prefix/lib/pkgconfig" "$prefix/include"
  rm -rf "$prefix/include/opus"
  cp -R "$opus/include/opus" "$prefix/include/"
  install -m 644 "$opus/lib/libopus.a" "$prefix/lib/"
  printf '%s\n' "prefix=$prefix" "Name: Opus" "Description: Opus audio codec (static)" \
    "Version: $opus_version" "Libs: -L\${prefix}/lib -lopus" "Cflags: -I\${prefix}/include/opus" \
    > "$prefix/lib/pkgconfig/opus.pc"
  export PKG_CONFIG_PATH="$prefix/lib/pkgconfig"
  # zlib and bzip2: Matroska tracks may be stored compressed with either, and
  # without them the demuxer passes the packets on still compressed.
  variant=(--enable-static --disable-shared --enable-pic --disable-debug --pkg-config-flags=--static
    --enable-zlib --enable-bzlib --enable-libopus)
fi

mkdir -p "$build"
cd "$build"

# shellcheck disable=SC2086
"$src/configure" \
  --prefix="$prefix" \
  --cc="${CC:-clang}" \
  "${variant[@]}" \
  --enable-pthreads --enable-neon \
  --enable-ffmpeg --enable-ffprobe --disable-ffplay \
  --disable-doc \
  --disable-autodetect --disable-network \
  --optflags="${OPTFLAGS:--Os}" \
  --extra-cflags="${EXTRA_CFLAGS:-}" \
  --extra-ldflags="${EXTRA_LDFLAGS:-}" \
  ${EXTRA_CONFIGURE:-}

if [ "$static" = 1 ] && ! grep -q '^#define FFMPEG_LICENSE "LGPL version 2.1 or later"$' config.h; then
  echo "not an LGPL 2.1+ build: $(grep FFMPEG_LICENSE config.h)" >&2
  exit 1
fi

make -j"$jobs"
make install
echo "installed to $prefix"
