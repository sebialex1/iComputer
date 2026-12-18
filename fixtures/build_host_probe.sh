#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
clang --target=arm64-apple-ios12.0 -ffreestanding -fno-builtin -Os \
    -c fixtures/host_probe.c -o "$TMP/host_probe.o"
ld64.lld -arch arm64 -platform_version ios 12.0 12.0 -e _main \
    -undefined dynamic_lookup -o fixtures/host_probe.macho "$TMP/host_probe.o"
echo "built fixtures/host_probe.macho"
