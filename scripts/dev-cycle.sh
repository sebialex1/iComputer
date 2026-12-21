#!/usr/bin/env bash
# Update the phone with the current tree without hand-building or hand-installing
# an APK.
#
# Two modes, because Android decides what is possible here:
#
#   ci     (default) Push the current branch, wait for the Android workflow to
#          build the APK for that exact commit, download it and install it over
#          the running app. The APK comes from the same CI signing key the phone
#          already trusts, so `adb install -r` keeps the app's data: imported
#          IPAs, containers and saves survive.
#
#   local  Build the library on this machine and repack the installed APK around
#          it. Much faster, but it needs the APK's signing key to be this
#          machine's debug key. When the installed app was signed elsewhere the
#          script stops and says so instead of silently asking for an uninstall,
#          because an uninstall deletes every imported IPA and container.
#
# Why there is no true hot swap: the manifest names libwineglass_android.so as
# the NativeActivity library, so the platform loads it from the APK's lib
# directory at activity start. That directory is not writable by the app, and
# Android 10 and later refuse to dlopen a library from the app's data directory
# for modern target SDKs. Replacing native code therefore means replacing the
# APK, and replacing the APK means installing it.
#
# Usage:
#   scripts/dev-cycle.sh ci            push, build, download, install, launch
#   scripts/dev-cycle.sh ci --no-push  build the pushed HEAD as-is, then install
#   scripts/dev-cycle.sh local         build + repack + sign + install locally
#   scripts/dev-cycle.sh install FILE  install an APK that is already on disk
#   scripts/dev-cycle.sh status        show the installed app's signer
#
# Environment:
#   WINEGLASS_PAT_FILE   token file for the GitHub API (default below)
#   WINEGLASS_DEVICE     adb serial (default: the only attached device)
#   WINEGLASS_PROFILE    cargo profile for `local` (default: dev)
set -euo pipefail

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
REPO_ROOT=$(cd -- "$SCRIPT_DIR/.." && pwd)
cd "$REPO_ROOT"

PACKAGE=io.github.sebialex1.wineglass
ACTIVITY=$PACKAGE.WineglassActivity
BRANCH=$(git branch --show-current)
PAT_FILE=${WINEGLASS_PAT_FILE:-/home/mxxme/.config/opencode/secrets/github_pat}
PROFILE=${WINEGLASS_PROFILE:-dev}
REPO_SLUG=sebialex1/iComputer

BUILD_TOOLS=${ANDROID_BUILD_TOOLS:-/home/mxxme/android-sdk/build-tools/34.0.0}
NDK=${ANDROID_NDK_HOME:-/opt/android-ndk}
APK_DIR=crates/wineglass-android/target/apk
DEV_APK=$APK_DIR/wineglass-android-arm64-dev.apk
KEYSTORE=crates/wineglass-android/target/android-certs/wineglass-debug.keystore

log() { printf '==> %s\n' "$*" >&2; }
die() { printf 'error: %s\n' "$*" >&2; exit 1; }

device() {
    if [ -n "${WINEGLASS_DEVICE:-}" ]; then
        printf '%s' "$WINEGLASS_DEVICE"
        return
    fi
    local serials
    serials=$(adb devices | awk 'NR > 1 && $2 == "device" { print $1 }')
    [ -n "$serials" ] || die "no adb device attached"
    [ "$(printf '%s\n' "$serials" | wc -l)" -eq 1 ] ||
        die "several devices attached; set WINEGLASS_DEVICE"
    printf '%s' "$serials"
}

launch() {
    adb -s "$(device)" shell am start -n "$PACKAGE/$ACTIVITY" >/dev/null
    log "launched $PACKAGE"
}

install() {
    local apk=$1
    [ -f "$apk" ] || die "no APK at $apk"
    log "installing $(basename "$apk") ($(stat -c %s "$apk") bytes)"
    # -r keeps data; -d only matters when the phone has a newer version.
    adb -s "$(device)" install -r -d "$apk"
}

github() {
    [ -r "$PAT_FILE" ] || die "no token file at $PAT_FILE"
    printf 'header = "Authorization: Bearer %s"\n' "$(cat "$PAT_FILE")" |
        curl -sK - -H 'Accept: application/vnd.github+json' "$@"
}

# Run id of the Android workflow for a commit, newest first.
run_for_sha() {
    github "https://api.github.com/repos/$REPO_SLUG/actions/workflows/android.yml/runs?per_page=20" |
        python3 -c '
import json,sys
sha=sys.argv[1]
for run in json.load(sys.stdin).get("workflow_runs",[]):
    if run["head_sha"]==sha:
        print(run["id"]); break
' "$1"
}

wait_for_run() {
    local id=$1 status conclusion
    while :; do
        read -r status conclusion < <(
            github "https://api.github.com/repos/$REPO_SLUG/actions/runs/$id" |
                python3 -c 'import json,sys; d=json.load(sys.stdin); print(d["status"], d.get("conclusion") or "-")'
        )
        log "run $id: $status"
        case "$status" in
            completed)
                [ "$conclusion" = success ] || die "run $id finished $conclusion"
                return
                ;;
        esac
        sleep 20
    done
}

download_apk() {
    local id=$1 dir
    dir=$(mktemp -d)
    github "https://api.github.com/repos/$REPO_SLUG/actions/runs/$id/artifacts" >"$dir/artifacts.json"
    local url
    url=$(python3 -c '
import json,sys
for a in json.load(open(sys.argv[1])).get("artifacts",[]):
    if a["name"]=="Wineglass-Android-arm64":
        print(a["archive_download_url"]); break
' "$dir/artifacts.json")
    [ -n "$url" ] || die "run $id has no Wineglass-Android-arm64 artifact"
    log "downloading the APK artifact"
    github -L -o "$dir/apk.zip" "$url"
    unzip -q -o "$dir/apk.zip" -d "$dir/out"
    local apk
    apk=$(find "$dir/out" -name '*.apk' | head -1)
    [ -n "$apk" ] || die "no APK inside the artifact"
    mkdir -p "$APK_DIR"
    cp "$apk" "$APK_DIR/wineglass-android-arm64-ci.apk"
    printf '%s' "$APK_DIR/wineglass-android-arm64-ci.apk"
}

mode_ci() {
    local no_push=${1:-}
    local sha head
    sha=$(git rev-parse HEAD)
    if [ "$no_push" != "--no-push" ]; then
        # Only push when the remote branch is behind this commit.
        if [ "$(git rev-parse "origin/$BRANCH" 2>/dev/null || echo none)" != "$sha" ]; then
            log "pushing $BRANCH at ${sha:0:12}"
            GIT_ASKPASS=${GIT_ASKPASS:-/tmp/wg-askpass.sh} GIT_TERMINAL_PROMPT=0 \
                git push origin "$BRANCH"
        fi
    fi
    local id
    id=$(run_for_sha "$sha")
    if [ -z "$id" ]; then
        log "no run yet for ${sha:0:12}; dispatching the Android workflow"
        github -X POST "https://api.github.com/repos/$REPO_SLUG/actions/workflows/android.yml/dispatches" \
            -d "{\"ref\":\"$BRANCH\"}" >/dev/null
        for _ in $(seq 1 30); do
            sleep 5
            id=$(run_for_sha "$sha")
            [ -n "$id" ] && break
        done
    fi
    [ -n "$id" ] || die "the workflow did not start for ${sha:0:12}"
    log "watching run $id for ${sha:0:12}"
    wait_for_run "$id"
    local apk
    apk=$(download_apk "$id")
    install "$apk"
    launch
}

# True when the installed APK and the local debug key share a certificate, i.e.
# `adb install -r` will be accepted without an uninstall.
local_key_matches() {
    [ -x "$BUILD_TOOLS/apksigner" ] || return 1
    [ -f "$KEYSTORE" ] || return 1
    local path installed local_cert
    path=$(adb -s "$(device)" shell pm path "$PACKAGE" | sed 's/package://' | tr -d '\r' | head -1)
    [ -n "$path" ] || return 1
    local tmp
    tmp=$(mktemp -d)
    adb -s "$(device)" pull "$path" "$tmp/base.apk" >/dev/null 2>&1 || return 1
    installed=$("$BUILD_TOOLS/apksigner" verify --print-certs "$tmp/base.apk" 2>/dev/null |
        sed -n 's/.*SHA-256 digest: //p' | head -1)
    local_cert=$(keytool -list -v -keystore "$KEYSTORE" -storepass android 2>/dev/null |
        sed -n 's/.*SHA256: //p' | head -1 | tr -d ':' | tr 'A-F' 'a-f')
    rm -rf "$tmp"
    [ -n "$installed" ] && [ "$installed" = "$local_cert" ]
}

mode_local() {
    local_key_matches || die "$(cat <<'EOF'
the installed app was signed with a different key than this machine's debug key,
so Android would reject the update and an uninstall would delete every imported
IPA, container and save. Nothing was changed.

Use `scripts/dev-cycle.sh ci` to get a build signed by CI's key, or accept the
loss once with `adb uninstall io.github.sebialex1.wineglass` and re-run `local`.
EOF
)"
    local abi_dir=$PROFILE
    [ "$PROFILE" = dev ] && abi_dir=debug
    log "building the library ($PROFILE)"
    (cd crates/wineglass-android &&
        ANDROID_NDK_HOME="$NDK" cargo ndk -t arm64-v8a -P 26 build \
            $( [ "$PROFILE" = release ] || printf -- '--profile %s' "$PROFILE" ) --locked)
    local so=crates/wineglass-android/target/aarch64-linux-android/$abi_dir/libwineglass_android.so
    [ -f "$so" ] || die "no library at $so"
    log "library built: $(stat -c %s "$so") bytes"
    # Repack around the installed base APK so resources and the manifest are the
    # ones the phone already has.
    local tmp path
    tmp=$(mktemp -d)
    path=$(adb -s "$(device)" shell pm path "$PACKAGE" | sed 's/package://' | tr -d '\r' | head -1)
    adb -s "$(device)" pull "$path" "$tmp/base.apk" >/dev/null 2>&1 || die "could not pull the installed APK"
    mkdir -p "$tmp/x"
    unzip -q "$tmp/base.apk" -d "$tmp/x"
    mkdir -p "$tmp/x/lib/arm64-v8a"
    cp "$so" "$tmp/x/lib/arm64-v8a/libwineglass_android.so"
    (cd "$tmp/x" && zip -q -r -X "$tmp/unsigned.apk" .)
    "$BUILD_TOOLS/zipalign" -p -f 4 "$tmp/unsigned.apk" "$tmp/aligned.apk"
    "$BUILD_TOOLS/apksigner" sign --ks "$KEYSTORE" --ks-pass pass:android \
        --key-pass pass:android --ks-key-alias androiddebugkey \
        --out "$DEV_APK" "$tmp/aligned.apk"
    rm -rf "$tmp"
    install "$DEV_APK"
    launch
}

mode_status() {
    local path tmp
    path=$(adb -s "$(device)" shell pm path "$PACKAGE" | sed 's/package://' | tr -d '\r' | head -1)
    tmp=$(mktemp -d)
    adb -s "$(device)" pull "$path" "$tmp/base.apk" >/dev/null 2>&1 || die "could not pull the APK"
    "$BUILD_TOOLS/apksigner" verify --print-certs "$tmp/base.apk" | head -4
    log "local debug key:"
    keytool -list -v -keystore "$KEYSTORE" -storepass android 2>/dev/null |
        sed -n 's/.*SHA256: /  SHA256 /p' | head -1
    rm -rf "$tmp"
}

case "${1:-ci}" in
    ci) mode_ci "${2:-}" ;;
    local) mode_local ;;
    install) install "$2"; launch ;;
    status) mode_status ;;
    -h|--help|help) sed -n '2,32p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//' ;;
    *) die "unknown mode ${1}; run with --help for usage" ;;
esac
