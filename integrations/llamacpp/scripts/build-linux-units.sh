#!/usr/bin/env bash
# Build the linux llama-server unit archives shipped as release assets
# (tag llamacpp-units-b12655), from pinned ggml-org/llama.cpp b12655
# archives plus the pinned libgomp1 deb (decision 0016: the upstream
# linux .so files link libgomp.so.1 dynamically, so each unit bundles it
# with a $ORIGIN rpath on every ELF - zero system prerequisites).
#
# Run INSIDE the pinned ubuntu:22.04 container so every tool version
# (tar, gzip, patchelf) is fixed and the output is byte-for-byte
# reproducible between this run and llamacpp-units.yml's:
#
#   docker run --rm -v "$PWD:/w" -w /w \
#     ubuntu@sha256:b000e69a50ff940390233025e7a337fb8469b509e2334fa4d018ac30f3e18cdb \
#     bash integrations/llamacpp/scripts/build-linux-units.sh dist
#
# Determinism: tar --sort=name --mtime=@0 --owner=0 --group=0 piped to
# gzip -n, all inputs sha256-verified first. Output: OUT_DIR/{unit}.tar.gz
# + SHA256SUMS.txt + libgomp1-copyright.txt (for the app license_file).
set -euo pipefail

OUT=${1:-dist}
RELEASE=b12655
BASE="https://github.com/ggml-org/llama.cpp/releases/download/${RELEASE}"

# sha256 of each upstream archive (decision 0016 / i0-llamacpp spike).
declare -A UNITS=(
  [llama-server]="llama-${RELEASE}-bin-ubuntu-x64.tar.gz 372088458e55305e10989066b6f8f82541e96e4278539091b5a67f2223c4bbaf"
  [llama-server-vulkan]="llama-${RELEASE}-bin-ubuntu-vulkan-x64.tar.gz 5b495fb0ec0ba5c7cf9e342fb2222b0ccea8a6d3a591c7a7331d4dd53c251c39"
)
LIBGOMP_URL="https://archive.ubuntu.com/ubuntu/pool/main/g/gcc-12/libgomp1_12.3.0-1ubuntu1~22.04.3_amd64.deb"
LIBGOMP_SHA="870c27299185a5dd4accad3b15bf82a7409fd7073cccaa8025875307da4d0ce2"

export DEBIAN_FRONTEND=noninteractive
apt-get -o Acquire::Retries=3 update -qq
apt-get -o Acquire::Retries=3 install -y -qq \
  curl ca-certificates patchelf binutils xz-utils zstd gzip tar coreutils >/dev/null

WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT
mkdir -p "$OUT"

fetch() {  # url dest sha256
  curl -fsSL --retry 3 --retry-delay 10 -o "$2" "$1"
  got=$(sha256sum "$2" | cut -d' ' -f1)
  if [ "$got" != "$3" ]; then
    echo "hash mismatch $1: expected $3, got $got" >&2
    exit 1
  fi
}

# ---- libgomp.so.1 from the pinned deb ------------------------------------
fetch "$LIBGOMP_URL" "$WORK/libgomp1.deb" "$LIBGOMP_SHA"
mkdir -p "$WORK/deb"
(cd "$WORK/deb" && ar x "$WORK/libgomp1.deb" && tar -xf data.tar.*)
LIBGOMP=$(find "$WORK/deb" -name 'libgomp.so.1.0.0' | head -1)
[ -n "$LIBGOMP" ] || { echo "libgomp.so.1.0.0 missing from deb" >&2; exit 1; }

for unit in "${!UNITS[@]}"; do
  read -r asset sha <<< "${UNITS[$unit]}"
  fetch "$BASE/$asset" "$WORK/$asset" "$sha"
  stage="$WORK/stage-$unit"
  mkdir -p "$stage" "$WORK/u-$unit"
  tar -xf "$WORK/$asset" -C "$stage"
  # upstream trees have a single top dir (build/bin layout may nest once)
  root=$(find "$stage" -mindepth 1 -maxdepth 1 | head -1)
  if [ -d "$root" ] && [ "$(find "$stage" -mindepth 1 -maxdepth 1 | wc -l)" = 1 ]; then
    cp -a "$root"/. "$WORK/u-$unit"/
  else
    cp -a "$stage"/. "$WORK/u-$unit"/
  fi
  u="$WORK/u-$unit"
  cp "$LIBGOMP" "$u/libgomp.so.1"
  # in-unit soname links (libggml.so -> .so.1 -> .so.1.0.0) become real
  # files: the unit inventory/loader path expects files, not links.
  find "$u" -type l | while read -r l; do
    cp --remove-destination "$(readlink -f "$l")" "$l"
  done
  # libgomp.so.1 is NEEDED by libggml-*.so, whose own deps do not inherit
  # the exe's RUNPATH - every ELF in the flat unit gets $ORIGIN first.
  for f in "$u"/*; do
    [ -f "$f" ] || continue
    if patchelf --print-rpath "$f" >/dev/null 2>&1; then
      old=$(patchelf --print-rpath "$f")
      patchelf --set-rpath "\$ORIGIN${old:+:$old}" "$f"
    fi
  done
  [ -f "$u/llama-server" ] || { echo "llama-server missing in $unit" >&2; exit 1; }
  tar --sort=name --owner=0 --group=0 --numeric-owner --mtime=@0 \
    -cf - -C "$u" . | gzip -n > "$OUT/$unit-linux-x64.tar.gz"
  echo "built $unit-linux-x64.tar.gz ($(du -h "$OUT/$unit-linux-x64.tar.gz" | cut -f1))"
done

(cd "$OUT" && sha256sum *.tar.gz > SHA256SUMS.txt && cat SHA256SUMS.txt)
echo "build-linux-units: ok -> $OUT"
