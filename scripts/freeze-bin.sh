#!/usr/bin/env bash
# SPDX-License-Identifier: LGPL-2.1-or-later
#
# Build the fastloud CLI at the current commit and freeze a copy for
# validation and benchmarks: work/verify/fastloud-<shortrev>.
#
# Validations (ffref, synth, whole films) and benchmarks must run on a frozen
# copy, never on target/, so a rebuild cannot change the binary under them.
# This script makes sure the frozen copy really is the build of HEAD:
#   * refuses a dirty tracked tree (the name would lie),
#   * always runs `cargo build` (cheap when up to date) right before copying,
#   * refuses when work/verify/fastloud-<rev> exists with different content,
#   * writes work/verify/fastloud-<rev>.txt with rev, sha1 and build time.
#
# Usage:  scripts/freeze-bin.sh            # prints the frozen path
# Environment (optional):
#   CARGO_TARGET_DIR   target dir to build in (default: work/target-freeze)
#   CARGO_FEATURES     extra cargo features, e.g. fastloud-cli/cref
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root"

if [ -n "$(git status --porcelain --untracked-files=no)" ]; then
    echo "freeze-bin: tracked files are modified; commit first" >&2
    exit 1
fi
rev=$(git rev-parse --short HEAD)

export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-$root/work/target-freeze}
args=(build --release -p fastloud-cli)
if [ -n "${CARGO_FEATURES:-}" ]; then
    args+=(--features "$CARGO_FEATURES")
fi
cargo "${args[@]}" >&2

src=$CARGO_TARGET_DIR/release/fastloud
dst=$root/work/verify/fastloud-$rev
mkdir -p "$root/work/verify"
if [ -e "$dst" ]; then
    if ! cmp -s "$src" "$dst"; then
        echo "freeze-bin: $dst exists with different content; not overwriting" >&2
        exit 1
    fi
else
    cp "$src" "$dst"
fi
sha=$(shasum "$dst" | cut -d' ' -f1)
printf 'rev %s\nsha1 %s\nbuilt %s\ntarget %s\nfeatures %s\n' \
    "$(git rev-parse HEAD)" "$sha" "$(date '+%Y-%m-%d %H:%M:%S %z')" \
    "$CARGO_TARGET_DIR" "${CARGO_FEATURES:-}" > "$dst.txt"
echo "$dst"
