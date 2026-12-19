#!/usr/bin/env bash
# Test packaging wiring without AppImage tools, games, or network access.
set -euo pipefail
packaging=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
scratch=$(mktemp -d "${TMPDIR:-/tmp}/wineglass-appimage-test.XXXXXXXX")
trap 'rm -rf -- "$scratch"' EXIT

printf '#!/bin/sh\nexit 0\n' > "$scratch/icomputer"
printf '#!/bin/sh\nprintf "fixture launcher ran\\n"\n' > "$scratch/wineglass-launcher"
printf 'sample AppImage bootstrap\n' > "$scratch/runtime-x86_64"
cat > "$scratch/linuxdeploy" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
test "$1" = --appdir
appdir=$2
test "$3" = --executable
test "$5" = --executable
test "$7" = --desktop-file
test "$9" = --icon-file
mkdir -p "$appdir/usr/bin"
cp "$4" "$6" "$appdir/usr/bin/"
printf '# simulated linuxdeploy patch\n' >> "$appdir/usr/bin/icomputer"
ln -s usr/bin/wineglass-launcher "$appdir/AppRun"
STUB
cat > "$scratch/appimagetool" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
test "$1" = --runtime-file
test "$2" = "$APPIMAGE_RUNTIME"
test "$ARCH" = x86_64
cmp "$FIXTURE_RUNTIME" "$3/usr/bin/icomputer"
test ! -L "$3/AppRun"
test "$("$3/AppRun" --verify-bundle)" = "fixture launcher ran"
printf 'fixture package\n' > "$4"
STUB
chmod 755 "$scratch/icomputer" "$scratch/wineglass-launcher" "$scratch/linuxdeploy" "$scratch/appimagetool"
export LINUXDEPLOY="$scratch/linuxdeploy" APPIMAGETOOL="$scratch/appimagetool" APPIMAGE_RUNTIME="$scratch/runtime-x86_64"
export FIXTURE_RUNTIME="$scratch/icomputer"
bash "$packaging/build-appimage.sh" "$scratch/icomputer" "$scratch/wineglass-launcher" "$scratch/Wineglass-Linux-x86_64.AppImage"
grep -q 'fixture package' "$scratch/Wineglass-Linux-x86_64.AppImage"
echo "AppImage staging fixture passed"
