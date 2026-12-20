#!/bin/sh
set -eu

[ $# -eq 1 ] || {
    echo "usage: android/check-apk-manifest.sh <app.apk>" >&2
    exit 2
}
apk=$1

fail() {
    echo "error: $*" >&2
    exit 1
}

sdk=${ANDROID_HOME:-${ANDROID_SDK_ROOT:-}}
[ -n "$sdk" ] || fail "set ANDROID_HOME"
aapt2=$(ls -d "$sdk"/build-tools/*/aapt2 2>/dev/null | sort -V | tail -n 1 || true)
[ -n "$aapt2" ] || fail "no aapt2 in '$sdk/build-tools'"

tree=$(mktemp)
trap 'rm -f "$tree"' EXIT
"$aapt2" dump xmltree --file AndroidManifest.xml "$apk" >"$tree"

element_with_name() {
    awk -v element="$1" -v name="$2" '
        /E: / { inside = ($2 == element) }
        inside && index($0, ":name(") && index($0, "\"" name "\"") { found = 1; capture = 1; next }
        capture && /E: / { capture = 0 }
        capture && index($0, ":required(") { print $NF; capture = 0 }
        END { if (!found) exit 1 }
    ' "$tree"
}

element_with_name uses-permission android.permission.CAMERA >/dev/null ||
    fail "the APK does not declare android.permission.CAMERA"
for feature in android.hardware.camera.any android.hardware.camera android.hardware.camera.autofocus; do
    required=$(element_with_name uses-feature "$feature") || fail "the APK does not declare $feature"
    case $required in
    *:required\(0x0101028e\)=false) ;;
    *) fail "$feature is not declared android:required=\"false\" (found: ${required:-none})" ;;
    esac
done
echo "$apk declares android.permission.CAMERA and the camera features with android:required=\"false\""
