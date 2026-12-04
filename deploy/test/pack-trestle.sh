#!/bin/sh
# Packs a trestle binary the way its release does
# (.github/workflows/release-binaries.yml): `trestle-<target>.tar.gz`, with a
# leading `trestle-<target>/` directory, and its `trestle-<target>.sha256`.
#
#   pack-trestle.sh <trestle binary> <out dir> [<target>]
set -eu
bin=$1
out=$2
target=${3:-x86_64-unknown-linux-gnu}
archive="trestle-$target"
work=$(mktemp -d)
mkdir -p "$work/$archive" "$out"
cp "$bin" "$work/$archive/trestle"
tar -czf "$out/$archive.tar.gz" -C "$work" "$archive"
cd "$out"
if command -v sha256sum >/dev/null; then
  sha256sum "$archive.tar.gz" > "$archive.sha256"
else
  shasum -a 256 "$archive.tar.gz" > "$archive.sha256"
fi
rm -rf "$work"
