#!/usr/bin/env bash
# Build the Wineglass APK for 64-bit ARM Android.
#
# Pipeline:
#   1. cargo ndk -t arm64-v8a -P 26 build --release  -> libwineglass_android.so
#   2. javac packaging/java + d8                     -> classes.dex
#   3. aapt2 compile/link                            -> unsigned APK (manifest + resources)
#   4. add lib/arm64-v8a/libwineglass_android.so and classes.dex
#   5. zipalign -p 4                                 -> page-aligned native library
#   6. apksigner sign                                -> debug keystore, generated once
#   7. self-verify with apksigner verify and aapt2 dump badging; fail loudly
#
# The Java is a thin NativeActivity subclass for the document picker, clipboard
# and share sheet. There is no Gradle and no AndroidX.
#
# Environment:
#   ANDROID_HOME | ANDROID_SDK_ROOT  Android SDK root (required)
#   ANDROID_NDK_HOME                Android NDK root (required for the Rust build)
#   WINEGLASS_BOOTSTRAP_SDK=1       install missing SDK packages with sdkmanager
#   WINEGLASS_APK_DIR               output directory
#   WINEGLASS_ANDROID_SO            package this prebuilt .so, skip the Rust build
#
# The NDK platform is 26 because the AAudio backend links -laaudio, which only
# exists from API 26; the minSdk in the manifest is the same number.
set -euo pipefail

log() { printf '==> %s\n' "$*"; }
die() { printf 'error: %s\n' "$*" >&2; exit 1; }

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
REPO_ROOT=$(cd -- "$SCRIPT_DIR/.." && pwd)
CRATE_DIR="$REPO_ROOT/crates/wineglass-android"
PACKAGING_DIR="$CRATE_DIR/packaging"
MANIFEST="$PACKAGING_DIR/AndroidManifest.xml"
RES_DIR="$PACKAGING_DIR/res"
JAVA_DIR="$PACKAGING_DIR/java"

APP_PACKAGE="io.github.sebialex1.wineglass"
APP_ACTIVITY="$APP_PACKAGE.WineglassActivity"
LIB_NAME="libwineglass_android.so"
ABI="arm64-v8a"
MIN_SDK=26
TARGET_SDK=34
BUILD_TOOLS_VERSION="${ANDROID_BUILD_TOOLS_VERSION:-34.0.0}"
PLATFORM="android-$TARGET_SDK"

BUILD_DIR="${WINEGLASS_APK_DIR:-$CRATE_DIR/target/apk}"
APK_NAME="wineglass-android-arm64-debug.apk"
KEYSTORE="$CRATE_DIR/target/android-certs/wineglass-debug.keystore"
KEY_ALIAS="androiddebugkey"
KEYSTORE_PASS="android"

[ -f "$MANIFEST" ] || die "missing manifest: $MANIFEST"
[ -d "$RES_DIR" ] || die "missing resources: $RES_DIR"
[ -d "$JAVA_DIR" ] || die "missing Java sources: $JAVA_DIR"

# --- Android SDK / NDK discovery -------------------------------------------

SDK="${ANDROID_HOME:-${ANDROID_SDK_ROOT:-}}"
[ -n "$SDK" ] && [ -d "$SDK" ] || die \
    "no Android SDK found: set ANDROID_HOME or ANDROID_SDK_ROOT to an SDK root"

NDK="${ANDROID_NDK_HOME:-${ANDROID_NDK_ROOT:-${ANDROID_NDK:-}}}"

find_sdkmanager() {
    local candidate
    for candidate in \
        "$SDK/cmdline-tools/latest/bin/sdkmanager" \
        "$SDK/cmdline-tools/bin/sdkmanager" \
        "$SDK/tools/bin/sdkmanager"; do
        if [ -x "$candidate" ]; then
            printf '%s\n' "$candidate"
            return 0
        fi
    done
    command -v sdkmanager || return 1
}

bootstrap_sdk() {
    [ "${WINEGLASS_BOOTSTRAP_SDK:-0}" = "1" ] || return 0
    local sdkmanager
    sdkmanager=$(find_sdkmanager) || die \
        "WINEGLASS_BOOTSTRAP_SDK=1 but sdkmanager was not found; install the Android cmdline-tools"
    command -v java >/dev/null || die "sdkmanager needs a JDK 17+ on PATH"
    log "Accepting SDK licenses"
    yes | "$sdkmanager" --sdk_root="$SDK" --licenses >/dev/null || true
    log "Installing build-tools;$BUILD_TOOLS_VERSION and platforms;$PLATFORM"
    "$sdkmanager" --sdk_root="$SDK" "build-tools;$BUILD_TOOLS_VERSION" "platforms;$PLATFORM"
}

BUILD_TOOLS="$SDK/build-tools/$BUILD_TOOLS_VERSION"
ANDROID_JAR="$SDK/platforms/$PLATFORM/android.jar"

if [ ! -x "$BUILD_TOOLS/aapt2" ] || [ ! -f "$ANDROID_JAR" ]; then
    bootstrap_sdk
fi

[ -x "$BUILD_TOOLS/aapt2" ] || die \
    "aapt2 not found at $BUILD_TOOLS/aapt2; install it with: sdkmanager \"build-tools;$BUILD_TOOLS_VERSION\" (or run with WINEGLASS_BOOTSTRAP_SDK=1)"
[ -x "$BUILD_TOOLS/apksigner" ] || die "apksigner not found in $BUILD_TOOLS"
[ -x "$BUILD_TOOLS/zipalign" ] || die "zipalign not found in $BUILD_TOOLS"
[ -x "$BUILD_TOOLS/d8" ] || die "d8 not found in $BUILD_TOOLS"
[ -f "$ANDROID_JAR" ] || die \
    "android.jar not found at $ANDROID_JAR; install it with: sdkmanager \"platforms;$PLATFORM\" (or run with WINEGLASS_BOOTSTRAP_SDK=1)"

command -v java >/dev/null || die "apksigner, d8 and keytool need a JDK on PATH"
command -v keytool >/dev/null || die "keytool not found: a JDK is required to generate the debug keystore"
command -v python3 >/dev/null || die "python3 not found: it writes the .so and classes.dex into the APK"

if [ -n "${JAVA_HOME:-}" ] && [ -x "$JAVA_HOME/bin/javac" ]; then
    JAVAC="$JAVA_HOME/bin/javac"
else
    JAVAC=$(command -v javac || true)
fi
[ -n "$JAVAC" ] || die "javac not found: a JDK is required to compile $JAVA_DIR"

# --- 1. Build the shared library -------------------------------------------

if [ -n "${WINEGLASS_ANDROID_SO:-}" ]; then
    SO="$WINEGLASS_ANDROID_SO"
    log "Using prebuilt shared library: $SO"
    [ -f "$SO" ] || die "WINEGLASS_ANDROID_SO points at a missing file: $SO"
else
    [ -n "$NDK" ] && [ -d "$NDK" ] || die \
        "no Android NDK found: set ANDROID_NDK_HOME to an NDK root"
    command -v cargo >/dev/null || die "cargo not found: install the Rust toolchain"
    cargo ndk --version >/dev/null 2>&1 || die \
        "cargo-ndk not found: install it with: cargo install cargo-ndk"

    log "Building $LIB_NAME for $ABI, NDK platform $MIN_SDK (release)"
    (
        cd "$CRATE_DIR"
        ANDROID_NDK_HOME="$NDK" cargo ndk -t "$ABI" -P "$MIN_SDK" build --release --locked
    )
    SO="$CRATE_DIR/target/aarch64-linux-android/release/$LIB_NAME"
    [ -f "$SO" ] || die "the Rust build did not produce $SO"
fi

# --- 2. Compile the Java activity into classes.dex -------------------------

mkdir -p "$BUILD_DIR"
CLASSES_DIR="$BUILD_DIR/java-classes"
DEX_DIR="$BUILD_DIR/dex"
COMPILED_RES="$BUILD_DIR/compiled-res.zip"
UNSIGNED_APK="$BUILD_DIR/wineglass-unsigned.apk"
ALIGNED_APK="$BUILD_DIR/wineglass-aligned.apk"
FINAL_APK="$BUILD_DIR/$APK_NAME"
STAGE_DIR="$BUILD_DIR/stage"

rm -rf "$STAGE_DIR" "$CLASSES_DIR" "$DEX_DIR" \
    "$UNSIGNED_APK" "$ALIGNED_APK" "$FINAL_APK" "$COMPILED_RES"
mkdir -p "$STAGE_DIR/lib/$ABI" "$CLASSES_DIR" "$DEX_DIR"

mapfile -t JAVA_SOURCES < <(find "$JAVA_DIR" -name '*.java' -print | sort)
[ "${#JAVA_SOURCES[@]}" -gt 0 ] || die "no Java sources under $JAVA_DIR"

log "Compiling Java (${#JAVA_SOURCES[@]} source files)"
"$JAVAC" -source 8 -target 8 -Xlint:-options \
    -bootclasspath "$ANDROID_JAR" \
    -encoding UTF-8 \
    -d "$CLASSES_DIR" \
    "${JAVA_SOURCES[@]}"

mapfile -t CLASS_FILES < <(find "$CLASSES_DIR" -name '*.class' -print | sort)
log "Converting ${#CLASS_FILES[@]} class files to classes.dex"
"$BUILD_TOOLS/d8" --min-api "$MIN_SDK" --lib "$ANDROID_JAR" \
    --output "$DEX_DIR" "${CLASS_FILES[@]}"
CLASSES_DEX="$DEX_DIR/classes.dex"
[ -f "$CLASSES_DEX" ] || die "d8 did not produce $CLASSES_DEX"

# --- 3. Compile resources and link the APK ---------------------------------

log "Compiling resources"
"$BUILD_TOOLS/aapt2" compile --dir "$RES_DIR" -o "$COMPILED_RES"

log "Linking the APK (minSdk $MIN_SDK, targetSdk $TARGET_SDK)"
"$BUILD_TOOLS/aapt2" link \
    -o "$UNSIGNED_APK" \
    --manifest "$MANIFEST" \
    -I "$ANDROID_JAR" \
    --min-sdk-version "$MIN_SDK" \
    --target-sdk-version "$TARGET_SDK" \
    --version-code 1 \
    --version-name 0.1.0 \
    "$COMPILED_RES"

# --- 4. Add the native library and the dex ---------------------------------

log "Packaging $LIB_NAME and classes.dex"
cp "$SO" "$STAGE_DIR/lib/$ABI/$LIB_NAME"
# The library is stored uncompressed so zipalign can page-align it for direct
# mmap; the dex is deflated, which is all the platform needs.
python3 - "$UNSIGNED_APK" "$STAGE_DIR/lib/$ABI/$LIB_NAME" "$CLASSES_DEX" "lib/$ABI/$LIB_NAME" <<'PY'
import sys
import zipfile

apk_path, library_path, dex_path, library_name = sys.argv[1:5]


def add(apk, archive_name, path, compression):
    entry = zipfile.ZipInfo(archive_name, date_time=(1980, 1, 1, 0, 0, 0))
    entry.compress_type = compression
    entry.external_attr = 0o644 << 16
    with open(path, "rb") as source:
        apk.writestr(entry, source.read())


with zipfile.ZipFile(apk_path, "a") as apk:
    add(apk, library_name, library_path, zipfile.ZIP_STORED)
    add(apk, "classes.dex", dex_path, zipfile.ZIP_DEFLATED)
PY

# --- 5. Align ---------------------------------------------------------------

log "Aligning"
"$BUILD_TOOLS/zipalign" -p -f 4 "$UNSIGNED_APK" "$ALIGNED_APK"

# --- 6. Sign with a generated debug keystore -------------------------------

if [ ! -f "$KEYSTORE" ]; then
    log "Generating debug keystore: $KEYSTORE"
    mkdir -p "$(dirname "$KEYSTORE")"
    keytool -genkeypair -noprompt \
        -keystore "$KEYSTORE" \
        -storetype PKCS12 \
        -storepass "$KEYSTORE_PASS" \
        -keypass "$KEYSTORE_PASS" \
        -alias "$KEY_ALIAS" \
        -keyalg RSA \
        -keysize 2048 \
        -validity 10000 \
        -dname "CN=Wineglass Debug,O=Wineglass,C=US"
fi

log "Signing"
"$BUILD_TOOLS/apksigner" sign \
    --ks "$KEYSTORE" \
    --ks-key-alias "$KEY_ALIAS" \
    --ks-pass "pass:$KEYSTORE_PASS" \
    --key-pass "pass:$KEYSTORE_PASS" \
    --out "$FINAL_APK" \
    "$ALIGNED_APK"

# --- 7. Verify --------------------------------------------------------------

log "Verifying signature"
"$BUILD_TOOLS/apksigner" verify --print-certs "$FINAL_APK" \
    || die "apksigner verify failed for $FINAL_APK"

log "Inspecting package metadata"
BADGING=$("$BUILD_TOOLS/aapt2" dump badging "$FINAL_APK") \
    || die "aapt2 dump badging failed for $FINAL_APK"
printf '%s\n' "$BADGING"

grep -Fq "package: name='$APP_PACKAGE'" <<<"$BADGING" \
    || die "unexpected package name in $FINAL_APK (wanted $APP_PACKAGE)"
grep -Fq "launchable-activity: name='$APP_ACTIVITY'" <<<"$BADGING" \
    || die "unexpected launchable activity in $FINAL_APK (wanted $APP_ACTIVITY)"
grep -Fq "sdkVersion:'$MIN_SDK'" <<<"$BADGING" \
    || die "unexpected minSdkVersion in $FINAL_APK (wanted $MIN_SDK)"
grep -Fq "targetSdkVersion:'$TARGET_SDK'" <<<"$BADGING" \
    || die "unexpected targetSdkVersion in $FINAL_APK (wanted $TARGET_SDK)"
grep -Fq "native-code: '$ABI'" <<<"$BADGING" \
    || die "native code for $ABI is missing from $FINAL_APK"

log "APK: $FINAL_APK ($(du -h "$FINAL_APK" | cut -f1))"
