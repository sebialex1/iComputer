#!/usr/bin/env bash
# Rebuild fixtures/hello.macho from fixtures/hello.s (our own clean-room
# fixture; no Apple SDK or binaries involved).
# Requires: clang (aarch64 target) + ld64.lld (LLD Mach-O linker).
set -euo pipefail
cd "$(dirname "$0")/.."
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
clang --target=arm64-apple-ios12.0 -c fixtures/hello.s -o "$TMP/hello.o"
ld64.lld -arch arm64 -platform_version ios 12.0 12.0 -e _main \
    -undefined dynamic_lookup -o fixtures/hello.macho "$TMP/hello.o"
echo "built fixtures/hello.macho"
