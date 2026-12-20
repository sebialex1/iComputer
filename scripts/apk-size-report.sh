#!/usr/bin/env bash
# Print a Markdown size breakdown of a Wineglass APK and its native library.
# Usage: apk-size-report.sh <apk> [unstripped.so]   (append to $GITHUB_STEP_SUMMARY)
set -euo pipefail
APK=${1:?usage: apk-size-report.sh <apk> [unstripped.so]}
UNSTRIPPED=${2:-}
SIZE_TOOL=$(command -v llvm-size || ls "${ANDROID_NDK_HOME:-/nonexistent}"/toolchains/llvm/prebuilt/*/bin/llvm-size 2>/dev/null | head -n1 || true)

echo "## APK size"
echo
echo "Total: $(stat -c %s "$APK") bytes"
echo
echo "| Entry | Method | Stored bytes | Uncompressed bytes |"
echo "|---|---|---:|---:|"
python3 - "$APK" <<'PY'
import sys, zipfile
with zipfile.ZipFile(sys.argv[1]) as z:
    for i in sorted(z.infolist(), key=lambda i: -i.compress_size):
        m = "stored" if i.compress_type == 0 else "deflate"
        print(f"| {i.filename} | {m} | {i.compress_size} | {i.file_size} |")
PY
LIB_TMP=$(mktemp -d)
trap 'rm -rf "$LIB_TMP"' EXIT
unzip -qo "$APK" 'lib/*/*.so' -d "$LIB_TMP" || true
for so in "$LIB_TMP"/lib/*/*.so; do
    [ -f "$so" ] || continue
    echo
    echo "### Sections of $(basename "$so") (packaged)"
    if [ -n "$SIZE_TOOL" ]; then
        echo '```'
        "$SIZE_TOOL" -A "$so" | awk 'NF==3 && $2>0' | sort -k2 -n -r | head -15
        echo '```'
    else
        echo "llvm-size not found."
    fi
done
if [ -n "$UNSTRIPPED" ] && [ -f "$UNSTRIPPED" ]; then
    echo
    echo "Unstripped library: $(stat -c %s "$UNSTRIPPED") bytes (kept as the symbols artifact)."
fi
