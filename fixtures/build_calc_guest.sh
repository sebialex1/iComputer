#!/usr/bin/env bash
# Rebuild fixtures/calc_guest.macho from fixtures/calc_guest.c
# (clean-room freestanding ARM64 Mach-O guest app; no Apple SDK/binaries).
set -euo pipefail
cd "$(dirname "$0")/.."
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
clang --target=arm64-apple-ios12.0 -ffreestanding -fno-builtin -Os \
    -c fixtures/calc_guest.c -o "$TMP/calc_guest.o"
ld64.lld -arch arm64 -platform_version ios 12.0 12.0 -e _main \
    -undefined dynamic_lookup -o fixtures/calc_guest.macho "$TMP/calc_guest.o"
echo "built fixtures/calc_guest.macho"
