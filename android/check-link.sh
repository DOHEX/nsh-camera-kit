#!/bin/sh
set -eu

target=${1:-aarch64-linux-android}

fail() {
    echo "error: $*" >&2
    exit 1
}

here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/.." && pwd)

ndk=${ANDROID_NDK_HOME:-${ANDROID_NDK_LATEST_HOME:-}}
[ -n "$ndk" ] && [ -d "$ndk" ] || fail "set ANDROID_NDK_HOME"
readelf=$(ls "$ndk"/toolchains/llvm/prebuilt/*/bin/llvm-readelf 2>/dev/null | head -n 1 || true)
[ -n "$readelf" ] || fail "no llvm-readelf in '$ndk'"

cd "$root"
cargo rustc --locked --lib --target "$target" --crate-type cdylib -- -C link-dead-code
library="target/$target/debug/libnsh_camera_kit.so"
needed=$("$readelf" -d "$library" | sed -n 's/.*(NEEDED).*\[\(.*\)\]/\1/p')
for lib in libcamera2ndk.so libmediandk.so libandroid.so; do
    printf '%s\n' "$needed" | grep -qx "$lib" || fail "$library does not link $lib"
done
echo "$library links libcamera2ndk.so and libmediandk.so with Cargo and the NDK alone"
