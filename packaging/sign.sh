#!/bin/sh
# sign.sh <version>: writes dist/latest.json for dist/AirSecond-x86_64.AppImage, which src/update.rs reads. The key is
# in UPDATE_KEY, as a PEM file's text.
set -eu
cd "$(dirname "$0")/.."
image=dist/AirSecond-x86_64.AppImage
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
(umask 077 && printf '%s\n' "${UPDATE_KEY:?is not set}" > "$work/key")
public=$(openssl pkey -in "$work/key" -pubout -outform DER | tail -c 32 | base64)
if [ "$public" != "$(cat src/update.pub)" ]; then
    echo "The key does not belong to src/update.pub: installed copies would refuse this release." >&2
    exit 1
fi
size=$(stat -c %s "$image")
hash=$(sha256sum "$image")
printf '{"version":"%s","size":%s,"sha256":"%s"}' "$1" "$size" "${hash%% *}" > "$work/release"
openssl pkeyutl -sign -rawin -inkey "$work/key" -in "$work/release" -out "$work/signature"
signature=$(base64 -w0 "$work/signature")
jq -n --rawfile release "$work/release" --arg signature "$signature" \
    '{$release, $signature}' > dist/latest.json
