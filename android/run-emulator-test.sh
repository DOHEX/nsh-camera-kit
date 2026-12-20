#!/bin/sh
set -eu

host_package=com.longbridge.nsh.host
here=$(cd "$(dirname "$0")" && pwd)
app="$here/../examples/android-camera"

sdk=${ANDROID_HOME:-${ANDROID_SDK_ROOT:-}}
ANDROID_NDK_HOME=${ANDROID_NDK_HOME:-${ANDROID_NDK_LATEST_HOME:-}}
[ -n "$ANDROID_NDK_HOME" ] || {
    echo "error: set ANDROID_NDK_HOME" >&2
    exit 1
}
export ANDROID_NDK_HOME
adb="$sdk/platform-tools/adb"
[ -x "$adb" ] || adb=$(command -v adb)

"$adb" wait-for-device
"$adb" shell 'while [ "$(getprop sys.boot_completed)" != 1 ]; do sleep 1; done'

grant() {
    while true; do
        "$adb" shell pm grant "$host_package" android.permission.CAMERA >/dev/null 2>&1 || true
        sleep 1
    done
}
grant &
granter=$!
trap 'kill "$granter" 2>/dev/null || true' EXIT

cd "$app"
status=0
nsh test --target android || status=$?
if [ "$status" -ne 0 ]; then
    "$adb" logcat -d -v brief | grep -i -E 'nsh|camera|AImage|AndroidRuntime' | tail -n 400 >&2 || true
fi
exit "$status"
