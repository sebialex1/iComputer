#!/usr/bin/env bash
# Package exactly the CI-built launcher and runtime, without fetching anything.
set -euo pipefail

if [[ $# != 3 ]]; then
    echo "Usage: $0 /path/to/icomputer /path/to/wineglass-launcher /path/to/Wineglass-Linux-x86_64.AppImage" >&2
    exit 2
fi
: "${LINUXDEPLOY:?Provide an absolute path to the pinned linuxdeploy executable}"
: "${APPIMAGETOOL:?Provide an absolute path to the pinned appimagetool executable}"
: "${APPIMAGE_RUNTIME:?Provide an absolute path to the pinned x86_64 AppImage runtime file}"
[[ $LINUXDEPLOY = /* && -x $LINUXDEPLOY && $APPIMAGETOOL = /* && -x $APPIMAGETOOL &&
    $APPIMAGE_RUNTIME = /* && -s $APPIMAGE_RUNTIME ]] || {
    echo 'Invalid packaging tool or AppImage runtime path' >&2; exit 2;
}

runtime=$(realpath -- "$1")
launcher=$(realpath -- "$2")
output=$(realpath -m -- "$3")
[[ -x $runtime && -x $launcher && ${runtime##*/} == icomputer && ${launcher##*/} == wineglass-launcher &&
    $output == *.AppImage && ! -e $output ]] || {
    echo "Expected built executable inputs and a new AppImage output path" >&2; exit 2;
}
asset_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
appdir=$(mktemp -d "${TMPDIR:-/tmp}/wineglass-appimage.XXXXXXXX")
trap 'rm -rf -- "$appdir"' EXIT
mkdir -p -- "$(dirname -- "$output")"

# linuxdeploy creates AppRun, desktop integration, and collects non-system
# dependencies for both binaries. Libraries and the entrypoint stay in AppDir.
APPIMAGE_EXTRACT_AND_RUN=1 "$LINUXDEPLOY" --appdir "$appdir" \
    --executable "$launcher" \
    --executable "$runtime" \
    --desktop-file "$asset_dir/io.github.sebialex1.Wineglass.desktop" \
    --icon-file "$asset_dir/io.github.sebialex1.Wineglass.svg"
[[ -x $appdir/usr/bin/wineglass-launcher && -x $appdir/usr/bin/icomputer ]]
# linuxdeploy may patch ELF RPATH in AppDir. The launcher binds to the original
# runtime bytes, so restore those bytes. AppRun sets the AppDir library path.
install -m 755 -- "$runtime" "$appdir/usr/bin/icomputer"
# Replace any linuxdeploy-generated entrypoint (which may be a symlink)
# without writing through it into a bundled executable.
rm -f -- "$appdir/AppRun"
cat > "$appdir/AppRun" <<'APPRUN'
#!/bin/sh
set -eu
here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
export LD_LIBRARY_PATH="$here/usr/lib:$here/usr/lib/x86_64-linux-gnu${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
exec "$here/usr/bin/wineglass-launcher" "$@"
APPRUN
chmod 755 "$appdir/AppRun"
ARCH=x86_64 APPIMAGE_EXTRACT_AND_RUN=1 "$APPIMAGETOOL" --runtime-file "$APPIMAGE_RUNTIME" "$appdir" "$output"
