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
#   On Windows (MSYS2 shell with the MSVC environment, docs/library.md) only
#   STATIC=1 is supported. It builds with cl.exe, for Rust's MSVC toolchain.
#
# Environment variables (all optional):
#   NAME          variant name for build dir / prefix           (n9.0.2)
#   STATIC        1 = static libraries                          (0)
#   OPUS_PREFIX   STATIC=1: prefix with include/opus and lib/libopus.a
#                                        (the opus that pkg-config finds)
#   DEPS_PREFIX   Windows: prefix with static zlib, bzip2 and opus, e.g.
#                 C:/vcpkg/installed/x64-windows-static-md      (required)
#   MACOSX_DEPLOYMENT_TARGET
#                 STATIC=1: oldest macOS the libraries run on   (11.0)
#   OPTFLAGS      optimization flags passed to --optflags       (-Os)
#                 Homebrew's superenv strips every -O* argument and re-adds
#                 -Os for clang, so Homebrew's FFmpeg is effectively built -Os.
#                 Windows: -O2, FFmpeg's own default for cl.exe.
#   EXTRA_CFLAGS  appended to --extra-cflags   (e.g. -ffp-contract=off)
#   EXTRA_LDFLAGS appended to --extra-ldflags
#   EXTRA_CONFIGURE  extra arguments for ./configure
#   JOBS          parallel jobs                                 (all cores)
#   CC            compiler                                      (clang; Windows: cl.exe)
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
src="$root/third_party/FFmpeg"
windows=0
case "$(uname)" in
  MSYS* | MINGW* | CYGWIN*)
    windows=1
    root="$(cygpath -m "$root")" # C:/...: ends up in the .pc files, which Rust reads
    [ "${STATIC:-0}" = 1 ] || { echo "only STATIC=1 is supported on Windows" >&2; exit 1; }
    command -v cl.exe > /dev/null || { echo "no cl.exe on the PATH (see docs/library.md)" >&2; exit 1; }
    ;;
esac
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

pc() { # NAME VERSION LIBRARY INCLUDE_DIR: a .pc file for a library in the prefix
  printf '%s\n' "prefix=$prefix" "Name: $1" "Description: $1 (static)" "Version: $2" \
    "Libs: -L\${prefix}/lib -l$3" "Cflags: -I\${prefix}/$4" > "$prefix/lib/pkgconfig/$1.pc"
}
adopt() { # NAME FILE...: copies the first FILE found in $deps/lib to the prefix as NAME.lib
  local name="$1" f
  shift
  for f; do
    [ -f "$deps/lib/$f" ] && { install -m 644 "$deps/lib/$f" "$prefix/lib/$name.lib"; return; }
  done
  echo "no static $name in '$deps/lib' (set DEPS_PREFIX, see docs/library.md)" >&2
  exit 1
}

compiler=(--cc="${CC:-clang}" --enable-pthreads --enable-neon)
optflags=-Os
extra_cflags="${EXTRA_CFLAGS:-}"
extra_ldflags="${EXTRA_LDFLAGS:-}"
variant=(--enable-shared --disable-static --enable-debug --disable-stripping)
static_variant=(--enable-static --disable-shared --enable-pic --disable-debug --pkg-config-flags=--static
  --enable-zlib --enable-bzlib --enable-libopus)
if [ "$windows" = 1 ]; then
  deps="$(cygpath -u "${DEPS_PREFIX:?is not set, see docs/library.md}")"
  mkdir -p "$prefix/lib/pkgconfig" "$prefix/include"
  adopt zlib zlib.lib zs.lib libzs.lib zlibstatic.lib z.lib
  adopt bz2 bz2.lib libbz2.lib
  adopt opus opus.lib
  rm -rf "$prefix/include/opus"
  cp -R "$deps"/include/{opus,zlib.h,zconf.h,bzlib.h} "$prefix/include/"
  pc zlib "$(sed -n 's/^#define ZLIB_VERSION "\(.*\)"/\1/p' "$prefix/include/zlib.h" | tr -d '\r')" zlib include
  pc opus "$(sed -n 's/^Version: *//p' "$deps/lib/pkgconfig/opus.pc" | tr -d '\r')" opus include/opus
  PKG_CONFIG_PATH="$(cygpath -u "$prefix")/lib/pkgconfig"
  export PKG_CONFIG_PATH
  compiler=(--toolchain=msvc --arch=x86_64 --target-os=win64 --enable-w32threads)
  [ -z "${CC:-}" ] || compiler+=(--cc="$CC")
  optflags=-O2
  extra_cflags="-MD -I$prefix/include $extra_cflags" # -MD: the C runtime as a DLL, as in Rust programs
  extra_ldflags="-libpath:$prefix/lib $extra_ldflags"
  variant=("${static_variant[@]}")
elif [ "$static" = 1 ]; then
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
  pc opus "$opus_version" opus include/opus
  export PKG_CONFIG_PATH="$prefix/lib/pkgconfig"
  # zlib and bzip2: Matroska tracks may be stored compressed with either, and
  # without them the demuxer passes the packets on still compressed.
  variant=("${static_variant[@]}")
fi

mkdir -p "$build"
cd "$build"

# shellcheck disable=SC2086
"$src/configure" \
  --prefix="$prefix" \
  "${compiler[@]}" \
  "${variant[@]}" \
  --enable-ffmpeg --enable-ffprobe --disable-ffplay \
  --disable-doc \
  --disable-autodetect --disable-network \
  --optflags="${OPTFLAGS:-$optflags}" \
  --extra-cflags="$extra_cflags" \
  --extra-ldflags="$extra_ldflags" \
  ${EXTRA_CONFIGURE:-}

if [ "$static" = 1 ] && ! grep -q '^#define FFMPEG_LICENSE "LGPL version 2.1 or later"$' config.h; then
  echo "not an LGPL 2.1+ build: $(grep FFMPEG_LICENSE config.h)" >&2
  exit 1
fi

make -j"$jobs"
make install
echo "installed to $prefix"
