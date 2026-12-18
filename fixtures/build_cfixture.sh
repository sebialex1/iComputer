#!/usr/bin/env bash
# Rebuild fixtures/cfixture.macho from fixtures/cfixture.c (our own
# freestanding fixture; no Apple SDK/libc headers involved).
# Requires: clang (aarch64 target) + ld64.lld (LLD Mach-O linker).
set -euo pipefail
cd "$(dirname "$0")/.."
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
clang --target=arm64-apple-ios12.0 -ffreestanding -fno-builtin -Os \
    -c fixtures/cfixture.c -o "$TMP/cfixture.o"
ld64.lld -arch arm64 -platform_version ios 12.0 12.0 -e _main \
    -undefined dynamic_lookup -o fixtures/cfixture.macho "$TMP/cfixture.o"
echo "built fixtures/cfixture.macho"
