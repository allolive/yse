#!/bin/bash
# SPDX-License-Identifier: GPL-2.0-or-later
# release-tarball.sh [<commit>] [<out dir>]
#
# The source release made for the yse package in yacer (github.com/allolive/yacer):
#   https://github.com/allolive/yse/releases/download/yse-<ver>/yse-<ver>.tar.xz
# where <ver> is the commit's 10-character short hash (the package's PKG_VERSION).
# It holds the tree at that commit under yse-<ver>/ and the Rust core's crates
# vendored at the versions in core/Cargo.lock (the package builds offline).
# Reproducible: sorted, owner 0, fixed modes whatever the umask, the commit's
# time, xz on one thread. Prints the tarball's sha256 (the package's PKG_SHA256)
# and writes it beside the tarball.
#
# Made with cargo 1.99.1: cargo vendor's .cargo-checksum.json differs between cargo
# versions, so another cargo makes another tarball. With rustup:
#   rustup toolchain install 1.99.1 --profile minimal; RUSTUP_TOOLCHAIN=1.99.1 scripts/release-tarball.sh
set -euo pipefail
want=1.99.1
have=$(cargo --version | cut -d' ' -f2)
[ "$have" = "$want" ] || { echo "cargo $have: releases are made with cargo $want (see the top of $0)" >&2; exit 1; }
here=$(cd "$(dirname "$0")/.." && pwd)
commit=$(git -C "$here" rev-parse --verify "${1:-HEAD}^{commit}")
ver=$(git -C "$here" rev-parse --short=10 "$commit")
out=$(mkdir -p "${2:-.}" && cd "${2:-.}" && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
top="$work/yse-$ver"
mkdir -p "$top"
git -C "$here" archive "$commit" | tar -x -C "$top"
(
  cd "$top/core"
  export CARGO_TARGET_DIR="$work/target"
  cargo fetch --locked
  mkdir -p .cargo
  cargo vendor --locked vendor > .cargo/config.toml
)
rm -rf "$work/target"
when=$(git -C "$here" log -1 --format=%cI "$commit")
tarball="$out/yse-$ver.tar.xz"
tar -C "$work" --sort=name --owner=0 --group=0 --numeric-owner --mtime="$when" \
  --mode='u+rwX,go+rX,go-w' -cf - "yse-$ver" | xz -6 -T1 > "$tarball"
(cd "$out" && sha256sum "yse-$ver.tar.xz" | tee "yse-$ver.tar.xz.sha256")
