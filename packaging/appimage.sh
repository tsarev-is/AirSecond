#!/bin/sh
# Builds dist/AirSecond-x86_64.AppImage. Needs Docker, so that the result does not depend on this computer.
# IMAGE names a container image that is ready, so that it does not have to be built.
set -eu
cd "$(dirname "$0")/.."
image=${IMAGE:-airsecond-appimage}
rust=$(sed -n 's/^rust-version = "\(.*\)"/\1/p' Cargo.toml)
[ -n "${IMAGE:-}" ] || docker build -t "$image" --build-arg "RUST=$rust" - < packaging/Dockerfile
target=${CARGO_TARGET_DIR:-$PWD/target}/appimage
mkdir -p dist "$target/cargo"
docker run --rm -u "$(id -u):$(id -g)" -e HOME=/tmp -e CARGO_HOME=/build/cargo -e CARGO_TARGET_DIR=/build \
    -v "$PWD:/src:ro" -v "$target:/build" -v "$PWD/dist:/out" -w /src \
    "$image" bash packaging/bundle.sh
