#!/bin/sh
set -eu

usage="usage: android/build-aar.sh [--check]"

case "${1:-}" in
"") check=false ;;
--check) check=true ;;
*)
    echo "$usage" >&2
    exit 2
    ;;
esac

fail() {
    echo "error: $*" >&2
    exit 1
}

here=$(cd "$(dirname "$0")" && pwd)
aar="$here/nsh-camera-kit.aar"
manifest="$here/AndroidManifest.xml"

command -v zip >/dev/null 2>&1 || fail "zip is required"
command -v unzip >/dev/null 2>&1 || fail "unzip is required"

out=$(mktemp -d)
trap 'rm -rf "$out"' EXIT
mkdir "$out/aar"
cp "$manifest" "$out/aar/AndroidManifest.xml"
TZ=UTC touch -t 202601010000 "$out/aar/AndroidManifest.xml"
(cd "$out/aar" && TZ=UTC zip -q -X -D "$out/built.aar" AndroidManifest.xml)

entries() {
    unzip -Z1 "$1" | sort
}

if $check; then
    [ -f "$aar" ] || fail "android/nsh-camera-kit.aar is missing; run android/build-aar.sh"
    [ "$(entries "$aar")" = "AndroidManifest.xml" ] ||
        fail "android/nsh-camera-kit.aar must hold AndroidManifest.xml only, found: $(entries "$aar" | tr '\n' ' ')"
    unzip -p "$aar" AndroidManifest.xml | cmp -s - "$manifest" ||
        fail "android/nsh-camera-kit.aar does not carry android/AndroidManifest.xml; run android/build-aar.sh"
    echo "android/nsh-camera-kit.aar matches android/AndroidManifest.xml and holds no code"
else
    cp "$out/built.aar" "$aar"
    echo "built android/nsh-camera-kit.aar"
fi
